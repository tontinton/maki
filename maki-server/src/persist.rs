//! The one way a session reaches disk: the host decides what a session holds
//! and when it first exists, and every write goes through one writer.
//!
//! [`StorageWriter`] is a coalescing write-behind cache with incremental
//! JSONL persistence. The host posts session snapshots keyed by session id;
//! the writer task drains the newest snapshot of every session per wake and
//! performs O(delta) appends. Deletes travel through the same per-session
//! slot as saves, so whichever the host asked for last is what reaches disk.
//!
//! Every entry carries the claim it is written under, and the writer holds
//! none of its own. A session stays locked exactly while its owner has it open
//! or a write for it is still queued, so an owner that lets go frees it the
//! moment its last snapshot lands. There is no release message that could
//! overtake that snapshot.
//!
//! Other state files have no session to coalesce under, so they ride the
//! wake itself as one-off jobs and land in the order they were queued.
//!
//! [`SessionKeeper`] is what decides a write: it folds the client's proposal
//! with what the host itself knows ([`HostFacts`]) and hands the writer only
//! a real change. A session the host drives itself proposes through the same
//! keeper, as maki-agent's [`Persist`], so there is one set of rules.
//!
//! Once a session's loop stopped, its host finishes it: one last checkpoint
//! with whatever the loop added while it stopped, then a flush, so what a
//! stop cut short reaches disk before anyone is told the session ended.

use std::collections::{HashMap, HashSet};
use std::io;
use std::mem;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use maki_agent::session::{Persist, StoreError, StoredSession, save_new, tool_use_ids};
use maki_agent::{AgentEvent, Envelope, HistorySnapshot, SessionMailbox};
use maki_config::{Effect, PermissionRule};
use maki_providers::TokenUsage;
use maki_storage::id::MakiId;
use maki_storage::sessions::{SessionClaim, SessionError, SessionMeta, StoredEffect, StoredRule};
use maki_storage::{StateDir, StorageError, blocking};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::warn;

const SAVE_FAILED_PREFIX: &str = "Session save failed";
const SAVE_RECOVERED: &str = "Session save recovered";

type Pending = Arc<Mutex<HashMap<MakiId, Entry>>>;

type DeleteCallback = Box<dyn FnOnce(Result<(), SessionError>) + Send>;

type Job = Box<dyn FnOnce(&StateDir) + Send>;

enum Wake {
    /// With whom to tell once the flush is done.
    Flush(Option<oneshot::Sender<()>>),
    Run(Job),
}

/// One slot per session, holding whatever the host asked for last. Deletes
/// used to ride a side channel, where a flush queued before a delete could
/// drain a save enqueued after it, so the delete unlinked a session the host
/// had just saved.
enum Entry {
    Save(Arc<StoredSession>, SessionClaim),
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
                    Wake::Flush(done) => {
                        writer = writer.flushed(&writer_pending).await;
                        if let Some(done) = done {
                            let _ = done.send(());
                        }
                    }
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

    pub fn send(&self, session: Arc<StoredSession>, claim: SessionClaim) {
        self.enqueue(session.id, Entry::Save(session, claim));
    }

    /// Delete a session's files on the writer task; `done` fires there, so
    /// callers never block on disk. Deleting a session that was never written
    /// reports success, and a save enqueued afterwards supersedes the delete.
    /// A caller with the session open passes its claim. Any other session is
    /// claimed here and refused if another process has it, so a live session
    /// is never deleted from under its owner.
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

    /// Resolves once everything queued before the call was tried, and what
    /// failed before was tried again. Not the last try, [`Self::shutdown`]
    /// is. The wait borrows nothing, so a caller can let go of the writer
    /// before it waits, and never holds up the owner's shutdown.
    pub fn flush(&self) -> impl Future<Output = ()> + Send + 'static {
        let (done, flushed) = oneshot::channel();
        let queued = self.wake.send(Wake::Flush(Some(done))).is_ok();
        async move {
            if queued {
                let _ = flushed.await;
            }
        }
    }

    fn enqueue(&self, id: MakiId, entry: Entry) {
        lock(&self.pending).insert(id, entry);
        if self.wake.send(Wake::Flush(None)).is_err()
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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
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
                Entry::Save(session, claim) => {
                    let result = claim.persist(&*session);
                    if result.is_err() {
                        // `checkpoint` never resends an unchanged revision, so
                        // a dropped snapshot would miss disk for good.
                        // `or_insert` lets a newer op win; the shutdown flush
                        // is the last retry. The claim stays queued with it, so
                        // the session stays locked while a write is owed.
                        lock(pending)
                            .entry(id)
                            .or_insert(Entry::Save(session, claim));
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
        match StoredSession::delete(&claim, &self.dir) {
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

/// The one content check. A session is written only while this holds, so
/// the picker and `--continue` never offer an empty one. The shutdown report
/// asks the same question, so the report and the disk never disagree.
pub fn session_has_content(session: &StoredSession) -> bool {
    !session.messages().is_empty()
}

/// Stores a session no owner keeps open. The write lands before this
/// returns, so a caller told the id already finds it in a listing.
pub fn store_unopened(
    session: StoredSession,
    claim: &SessionClaim,
    dir: &StateDir,
) -> Result<MakiId, StoreError> {
    save_new(session, claim, dir)
}

/// Renames a session no owner keeps open. The claim taken here is its only
/// writer, and a live one is refused as busy.
pub fn retitle_unopened(id: MakiId, title: String, dir: &StateDir) -> Result<(), SessionError> {
    let (mut session, claim) = StoredSession::claim_and_load(id, dir)?;
    session.set_title(title);
    claim.persist(&session)
}

pub fn rules_to_stored(rules: &[PermissionRule]) -> Vec<StoredRule> {
    rules
        .iter()
        .map(|rule| StoredRule {
            tool: rule.tool.to_string(),
            scope: rule.scope.clone(),
            effect: match rule.effect {
                Effect::Allow => StoredEffect::Allow,
                Effect::Deny => StoredEffect::Deny,
            },
        })
        .collect()
}

/// What a checkpoint last handed to the writer: which session, how far along
/// it was, and when. The id is part of it because a session swapped in under
/// the same owner starts its revisions back at zero and would otherwise look
/// older than the stamp left by the one it replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub id: MakiId,
    pub revision: u64,
    pub content_revision: u64,
    pub at: Instant,
}

/// The queue a session's loop steers on, as the host stopping it sees it.
pub trait SteeredQueue: Send + Sync {
    /// Offers the loop nothing more, and returns the messages still queued,
    /// in one step: a loop winding down then takes nothing that is also kept
    /// as queued, so no message reaches the transcript and the queue both.
    fn withdraw(&self) -> Vec<String>;
}

/// What the host serving a session knows better than any client: what its
/// last request measured, which receipts its mailbox still waits on, and
/// what was queued when it stopped. Built by the host for each runtime it
/// spawns and fed from the events it relays.
pub struct HostFacts {
    mailbox: SessionMailbox,
    queue: Arc<dyn SteeredQueue>,
    context_size: AtomicU32,
    /// The first run this runtime serves. The tab's stream outlives the
    /// runtime, so what an older one still reports is not this one's measure.
    runs_from: u64,
    /// A rewind cut the transcript to nothing. It may have been filled since.
    emptied: AtomicBool,
    /// Set once the host stops the loop.
    stopped: Mutex<Option<Stopped>>,
}

/// What the host takes down as it stops the loop. A loop winding down still
/// adds to the transcript after the client's last checkpoint (a cancelled
/// run's cut-off note), and that must reach disk all the same.
struct Stopped {
    /// The queue as the host withdrew it, so a message typed during a run is
    /// kept.
    queue: Vec<String>,
    /// The client's last checkpoint since, which the host finishes.
    handed: Option<Handed>,
    /// The session as [`HostFacts::settle`] finished it.
    settled: Option<Arc<StoredSession>>,
}

/// A checkpoint the keeper made while the loop was stopping.
struct Handed {
    session: Arc<StoredSession>,
    claim: SessionClaim,
    /// Weak, so an owner shutting its writer down never waits on a host
    /// that is stuck.
    writer: Weak<StorageWriter>,
    /// The keeper held this revision back, so its write is owed even if the
    /// loop adds nothing.
    unsent: bool,
}

impl HostFacts {
    /// `context_size` is what the transcript the runtime starts on measures:
    /// the stored count.
    pub fn new(
        mailbox: SessionMailbox,
        queue: Arc<dyn SteeredQueue>,
        context_size: u32,
        runs_from: u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            mailbox,
            queue,
            context_size: AtomicU32::new(context_size),
            runs_from,
            emptied: AtomicBool::new(false),
            stopped: Mutex::default(),
        })
    }

    /// Every transcript change the runtime makes ends a turn, a compaction, a
    /// run or a rewind, and each of those reports what the transcript
    /// measures now.
    pub fn observe(&self, envelope: &Envelope) {
        if envelope.subagent.is_some() || envelope.run_id < self.runs_from {
            return;
        }
        let measured = match &envelope.event {
            AgentEvent::TurnComplete(turn) => turn
                .context_size
                .unwrap_or_else(|| u32::try_from(turn.usage.context_tokens()).unwrap_or(u32::MAX)),
            AgentEvent::CompactionDone {
                context_size_after, ..
            } => *context_size_after,
            AgentEvent::Done { context_size, .. } | AgentEvent::HistoryCut { context_size, .. } => {
                *context_size
            }
            _ => return,
        };
        self.context_size.store(measured, Ordering::Relaxed);
        if let AgentEvent::HistoryCut {
            keep_through: None, ..
        } = &envelope.event
        {
            self.emptied.store(true, Ordering::Relaxed);
        }
    }

    /// Called before the loop is told to stop. The loop is offered nothing
    /// from then on, so the queue taken down here is exactly what is left.
    pub fn withdraw_queue(&self) {
        lock(&self.stopped).get_or_insert_with(|| Stopped {
            queue: self.queue.withdraw(),
            handed: None,
            settled: None,
        });
    }

    /// Once the loop stopped, the queue as the host left it: a run that
    /// ended between the withdrawal and the stop may have taken an item,
    /// which then reached the transcript and must not stay queued too.
    pub fn retake_queue(&self) {
        if let Some(stopped) = lock(&self.stopped).as_mut() {
            stopped.queue = self.queue.withdraw();
        }
    }

    /// Once the loop is stopping, every checkpoint is the one the host
    /// finishes when it stopped.
    fn hand_over(&self, handed: impl FnOnce() -> Handed) {
        if let Some(stopped) = lock(&self.stopped).as_mut() {
            stopped.handed = Some(handed());
        }
    }

    fn forget_handed(&self) {
        if let Some(stopped) = lock(&self.stopped).as_mut() {
            stopped.handed = None;
        }
    }

    /// The loop stopped. What it said while it stopped, a cancelled run's
    /// cut-off note among it, came after the client's last checkpoint, so
    /// the host writes the session handed over once more with the
    /// transcript as the loop left it, and waits until that is on disk. It
    /// holds the writer only to queue that write. One a rewind emptied leaves
    /// disk instead, as the client may have left before it heard of the cut.
    pub async fn settle(&self, transcript: &HistorySnapshot) {
        let handed = lock(&self.stopped)
            .as_mut()
            .and_then(|stopped| stopped.handed.take());
        let Some(Handed {
            mut session,
            claim,
            writer,
            unsent,
        }) = handed
        else {
            return;
        };
        let flushed = {
            let Some(writer) = writer.upgrade() else {
                return;
            };
            let mut meta = session.meta.clone();
            self.stamp(&mut meta);
            let (usage, revision) = (session.token_usage, session.revision());
            StoredSession::checkpoint(&mut session, Some(transcript), meta, usage, tool_use_ids);
            if let Some(stopped) = lock(&self.stopped).as_mut() {
                stopped.settled = Some(Arc::clone(&session));
            }
            if !session_has_content(&session) {
                if self.emptied.load(Ordering::Relaxed) {
                    writer.delete(session.id, Some(claim), |_| {});
                }
            } else if unsent || session.revision() != revision {
                writer.send(session, claim);
            }
            writer.flush()
        };
        flushed.await;
    }

    /// The session as the host last wrote it once the loop stopped, for an
    /// owner that keeps it open past this runtime (a reload): adopting any
    /// older copy, the next write would drop what the host added.
    pub fn take_settled(&self) -> Option<Arc<StoredSession>> {
        lock(&self.stopped).as_mut()?.settled.take()
    }

    pub fn context_size(&self) -> u32 {
        self.context_size.load(Ordering::Relaxed)
    }

    /// The host's word wins for every field it owns. A queue withdrawn empty
    /// leaves the client's, which is where a queue an agent error took off
    /// the live one is kept for recovery.
    fn stamp(&self, meta: &mut SessionMeta) {
        meta.context_size = self.context_size();
        meta.pending_background = self.mailbox.unsettled();
        if let Some(stopped) = lock(&self.stopped)
            .as_ref()
            .filter(|stopped| !stopped.queue.is_empty())
        {
            meta.queued_messages.clone_from(&stopped.queue);
        }
    }
}

/// The host's half of a checkpoint. The client proposes the session as it
/// sees it and the keeper decides what of it reaches disk: it stamps the
/// fields the host owns, writes only on a real change and holds
/// keystroke-only changes back for `soft_delay`. A session leaves disk only
/// through [`Self::delete`] or [`Self::delete_if_emptied`]. No dirty flags and no per-event save calls, so
/// there is nothing left to forget.
pub struct SessionKeeper {
    writer: Arc<StorageWriter>,
    host: Option<Arc<HostFacts>>,
    sent: Option<Sent>,
}

impl SessionKeeper {
    pub fn new(writer: Arc<StorageWriter>) -> Self {
        Self {
            writer,
            host: None,
            sent: None,
        }
    }

    /// A runtime serves the session from here on.
    pub fn attach(&mut self, host: Arc<HostFacts>) {
        self.host = Some(host);
    }

    /// The owner is about to take another session. The host hands nothing more
    /// over from here on, and finishes the owner's last checkpoint, which comes
    /// after this, once its session ended, see [`HostFacts::settle`].
    pub fn leave(&self) {
        if let Some(host) = &self.host {
            host.withdraw_queue();
        }
    }

    /// The session was replaced under its owner (a load, a new session), so
    /// the runtime that served it no longer speaks for it.
    pub fn detach(&mut self) {
        self.host = None;
    }

    pub fn sent(&self) -> Option<&Sent> {
        self.sent.as_ref()
    }

    pub fn writer(&self) -> &Arc<StorageWriter> {
        &self.writer
    }

    /// `session` is the owner's copy: it adopts `transcript` and the stamped
    /// `meta` in place, so the snapshot queued for the writer is a refcount
    /// bump, and `checkpoint` never resends a revision it already sent. Once
    /// the host is stopping the loop, it gets each checkpoint to finish, see
    /// [`HostFacts::settle`].
    pub fn checkpoint(
        &mut self,
        session: &mut Arc<StoredSession>,
        claim: &SessionClaim,
        transcript: Option<&HistorySnapshot>,
        mut meta: SessionMeta,
        usage: TokenUsage,
        soft_delay: Duration,
    ) {
        if let Some(host) = &self.host {
            host.stamp(&mut meta);
        }
        StoredSession::checkpoint(session, transcript, meta, usage, tool_use_ids);
        self.write(session, claim, soft_delay);
        if let Some(host) = &self.host {
            let unsent = self
                .sent
                .as_ref()
                .is_none_or(|last| last.id != session.id || last.revision != session.revision());
            host.hand_over(|| Handed {
                session: Arc::clone(session),
                claim: claim.clone(),
                writer: Arc::downgrade(&self.writer),
                unsent,
            });
        }
    }

    fn write(&mut self, session: &Arc<StoredSession>, claim: &SessionClaim, soft_delay: Duration) {
        // An empty transcript never replaces a stored one: a restore repaired
        // down to nothing would wipe the only copy. Only an explicit delete
        // takes a session off disk.
        if !session_has_content(session) {
            return;
        }
        let sent = Sent {
            id: session.id,
            revision: session.revision(),
            content_revision: session.content_revision(),
            at: Instant::now(),
        };
        if let Some(last) = &self.sent
            && last.id == sent.id
        {
            if last.revision == sent.revision {
                return;
            }
            // Only meta moved: a keystroke in the draft, the queue or a
            // session rule. Each one costs a meta record plus an fsync, so they
            // land at most once per `soft_delay`, which bounds what a crash
            // takes with it. Anything the agent produced skips the wait.
            if last.content_revision == sent.content_revision && last.at.elapsed() < soft_delay {
                return;
            }
        }

        self.writer.send(Arc::clone(session), claim.clone());
        self.sent = Some(sent);
    }

    /// Deletes the session this keeper writes. A save queued after it still
    /// wins, see [`StorageWriter::delete`], so the host's last checkpoint
    /// goes too.
    pub fn delete(
        &mut self,
        claim: SessionClaim,
        done: impl FnOnce(Result<(), SessionError>) + Send + 'static,
    ) {
        if let Some(host) = self.host.take() {
            host.forget_handed();
        }
        self.remove(claim, done);
    }

    /// The session stays this keeper's: the next write stores it in full.
    fn remove(
        &mut self,
        claim: SessionClaim,
        done: impl FnOnce(Result<(), SessionError>) + Send + 'static,
    ) {
        let id = claim.id();
        if self.sent.as_ref().is_some_and(|last| last.id == id) {
            self.sent = None;
        }
        self.writer.delete(id, Some(claim), done);
    }

    /// A rewind the host made emptied `session`, which the picker would
    /// still offer to resume. The user asked for it, so it leaves disk under
    /// `claim` whether or not this keeper wrote it, unless a turn since
    /// filled it again. The host keeps serving it, so a prompt after brings
    /// it back.
    pub fn delete_if_emptied(&mut self, session: &StoredSession, claim: &SessionClaim) {
        if !session_has_content(session) {
            self.remove(claim.clone(), |_| {});
        }
    }
}

/// A session the host drives itself proposes only as a turn ends, so
/// nothing it hands over waits for company.
impl Persist for SessionKeeper {
    fn keep(
        &mut self,
        session: &mut Arc<StoredSession>,
        claim: &SessionClaim,
        transcript: &HistorySnapshot,
        meta: SessionMeta,
        usage: TokenUsage,
    ) {
        self.checkpoint(
            session,
            claim,
            Some(transcript),
            meta,
            usage,
            Duration::ZERO,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::pin::pin;

    use futures::FutureExt;
    use maki_agent::{History, ToolOutput};
    use maki_providers::{Message, Role};
    use maki_storage::model::{persist_model, push_recent, read_model, read_recents};
    use maki_storage::sessions::{SESSIONS_DIR, StoredMode};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::mpsc::UnboundedReceiver;
    use tokio::sync::oneshot;

    use super::*;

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
    const QUEUE_KEPT: &str = "a message queued when the host stopped must reach disk";
    const KEEPER_LET_GO: &str = "a dropped keeper holds no writer reference";
    const STALE_MEASURE: &str = "only this runtime's runs measure its transcript";
    const NOT_WIPED: &str = "an empty history must not replace the transcript it came from";
    const LAST_WORDS: &str = "what the loop added while it stopped must reach disk";
    const SETTLE_WAITS: &str = "settle returns only once its write landed";
    const SETTLE_LET_GO: &str = "settle must not hold the writer while it waits for the disk";
    const SETTLED_ADOPTED: &str = "an owner keeping the session must see what the host wrote";
    const EMPTIED_DELETES: &str =
        "a rewind to empty deletes the session whoever wrote it, unless it was filled again";
    const RUNS_FROM: u64 = 3;
    const CONTEXT_BEFORE: u32 = 40_000;
    const CONTEXT_AFTER: u32 = 6_000;
    const CONTEXT_RESUMED: u32 = 12_000;
    const CONTEXT_WINDOW: u32 = 200_000;

    /// A session as the release build writes it: a full rewrite followed by
    /// appended records, the last meta record winning. Inline rather than a
    /// file, which the Nix source filter would leave out.
    const RELEASE_FIXTURE: &str = r#"{"t":"header","v":3,"id":"CNK1hV6GWoysH3KQMm5zq","model":"anthropic/claude-sonnet-4","cwd":"/home/user/project","created_at":1765000000}
{"t":"msg","d":{"role":"user","content":[{"type":"text","text":"fix the login bug"}]}}
{"t":"msg","d":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_read","name":"read","input":{"path":"src/auth.rs"}}],"created_at":1765000001000}}
{"t":"msg","d":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_read","content":"fn login() {}"}],"created_at":1765000002000}}
{"t":"meta","title":"fix the login bug","token_usage":{"input_tokens":900,"output_tokens":120,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"updated_at":1765000002,"mode":"build","plan_path":null,"plan_written":false,"session_rules":[],"context_size":9000,"thinking":{"kind":"adaptive"}}
{"t":"msg","d":{"role":"assistant","content":[{"type":"text","text":"Fixed: the session cookie expired early."}],"created_at":1765000003000}}
{"t":"meta","title":"fix the login bug","token_usage":{"input_tokens":1200,"output_tokens":300,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"updated_at":1765000003,"usage_by_spec":{"anthropic/claude-sonnet-4":{"input":1200,"output":300,"cache_creation":0,"cache_read":0,"cost":0.0081}},"mode":"build","plan_path":null,"plan_written":false,"session_rules":[{"tool":"bash","scope":"cargo test","effect":"allow"}],"context_size":18000,"input_draft":"now the tests","queued_messages":["and update the docs"],"thinking":{"kind":"adaptive"},"pending_background":["toolu_bg"]}
"#;
    const FIXTURE_ID: &str = "CNK1hV6GWoysH3KQMm5zq";
    const FIXTURE_TITLE: &str = "fix the login bug";
    const FIXTURE_PROMPT: &str = "fix the login bug";
    const FIXTURE_REPLY: &str = "Fixed: the session cookie expired early.";
    const FIXTURE_DRAFT: &str = "now the tests";
    const FIXTURE_QUEUED: &str = "and update the docs";
    const FIXTURE_RECEIPT: &str = "toolu_bg";
    const FIXTURE_CONTEXT: u32 = 18_000;
    const FIXTURE_MESSAGES: usize = 4;
    const RELEASE_READS_IT: &str =
        "a host-written file must hold the records the release build writes, value for value";
    const META_RECORD: &str = "meta";
    const UPDATED_AT: &str = "updated_at";
    const FIXTURE_LOADS: &str = "a session the release build wrote must load";
    const HOST_WRITE_LOADS: &str = "what the host wrote back must load as it was";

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

    fn fresh(dir: &StateDir) -> (StoredSession, SessionClaim) {
        let claim = SessionClaim::fresh(dir);
        let mut session = StoredSession::new(MODEL, CWD);
        session.id = claim.id();
        (session, claim)
    }

    fn sessions_dir(dir: &StateDir) -> PathBuf {
        dir.path().join(SESSIONS_DIR)
    }

    fn message_texts(session: &StoredSession) -> Vec<String> {
        session
            .messages()
            .iter()
            .map(|m| m.user_text().unwrap_or_default().to_string())
            .collect()
    }

    fn msg_text(n: usize) -> String {
        format!("{MSG_PREFIX}{n}")
    }

    fn user_message(n: usize) -> Message {
        Message::user(msg_text(n))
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

        assert!(StoredSession::load(a_id, &dir).is_ok());
        assert_eq!(StoredSession::load(b_id, &dir).unwrap().title, "renamed");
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
        assert!(StoredSession::load(id, &dir).is_err());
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
        session.push_message(Message::user(RESUMED_MSG.into()));
        session.insert_tool_output(
            TOOL_ID.into(),
            Arc::new(ToolOutput::Plain(TOOL_TEXT.to_string().into())),
        );
        session.set_title(TITLE.into());

        let (second, second_warn_rx) = writer(&dir);
        let claim = SessionClaim::acquire(id, &dir).expect("the first run let go");
        second.send(Arc::new(session.clone()), claim);
        drain(second).await;

        let loaded = StoredSession::load(id, &dir).unwrap();
        assert_eq!(
            message_texts(&loaded),
            [msg_text(0), msg_text(1), RESUMED_MSG.to_string()]
        );
        assert_eq!(loaded.title, TITLE);
        match loaded.tool_outputs().get(TOOL_ID).map(Arc::as_ref) {
            Some(ToolOutput::Plain(out)) => assert_eq!(out.text, TOOL_TEXT),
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
        assert!(StoredSession::load(id, &dir).is_ok());
    }

    /// An owner that swaps its session out drops its claim right after
    /// queueing the last snapshot. The session must stay locked until that
    /// snapshot is on disk and be free right after, without anyone telling
    /// the writer.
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
            message_texts(&StoredSession::load(id, &dir).unwrap()),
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
        session.push_message(Message::user(RESUMED_MSG.into()));
        writer.send(Arc::new(session), claim);
        drain(writer).await;

        let loaded = StoredSession::load(id, &dir).unwrap();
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

        assert!(StoredSession::load(id, &dir).is_ok());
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
        assert!(StoredSession::load(id, &dir).is_err());

        session.push_message(Message::user(RESUMED_MSG.into()));
        writer.send(Arc::new(session), claim);
        drain(writer).await;

        let loaded = StoredSession::load(id, &dir).unwrap();
        assert_eq!(
            message_texts(&loaded),
            [msg_text(0), RESUMED_MSG.to_string()]
        );
        assert!(warn_rx.is_empty());
    }

    /// The tab's queue as the host withdraws it.
    struct TypedQueue(Vec<String>);

    impl SteeredQueue for TypedQueue {
        fn withdraw(&self) -> Vec<String> {
            self.0.clone()
        }
    }

    fn host_facts(id: MakiId, queued: Vec<String>, context_size: u32) -> Arc<HostFacts> {
        HostFacts::new(
            SessionMailbox::register(id),
            Arc::new(TypedQueue(queued)),
            context_size,
            RUNS_FROM,
        )
    }

    fn compacted(run_id: u64, context_size_after: u32) -> Envelope {
        Envelope {
            event: AgentEvent::CompactionDone {
                context_size_before: CONTEXT_BEFORE,
                context_size_after,
                context_window: CONTEXT_WINDOW,
                summary: String::new(),
                duration_ms: 0,
                plugin: None,
            },
            subagent: None,
            run_id,
        }
    }

    /// The quit: the host withdraws the queue before it stops the loop, so
    /// the tab's last checkpoint stores what was queued then, whatever the
    /// tab proposes.
    #[tokio::test]
    async fn a_quit_keeps_what_was_queued_when_the_host_stopped() {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        let writer = Arc::new(writer);
        let (mut session, claim) = fresh(&dir);
        session.push_message(user_message(0));
        let id = session.id;
        let facts = host_facts(id, vec![RESUMED_MSG.into()], 0);
        let mut keeper = SessionKeeper::new(Arc::clone(&writer));
        keeper.attach(Arc::clone(&facts));

        facts.withdraw_queue();
        keeper.checkpoint(
            &mut Arc::new(session),
            &claim,
            None,
            SessionMeta::default(),
            TokenUsage::default(),
            Duration::ZERO,
        );
        drop(keeper);
        drain(Arc::into_inner(writer).expect(KEEPER_LET_GO)).await;

        let saved = StoredSession::load(id, &dir).unwrap();
        assert_eq!(saved.meta.queued_messages, [RESUMED_MSG], "{QUEUE_KEPT}");
    }

    /// A quit while a run streams: the tab's last checkpoint comes before the
    /// loop hears the stop, so the cut-off note the loop adds as it stops is
    /// the host's to write. The host holds the writer only to queue that
    /// write, so the owner's shutdown never waits on it, and an owner that
    /// keeps the session (a reload) adopts what the host wrote.
    #[tokio::test]
    async fn the_host_writes_what_the_loop_added_after_the_last_checkpoint() {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        let (session, claim) = fresh(&dir);
        let id = session.id;
        let facts = host_facts(id, Vec::new(), 0);
        // The owner's, which outlives the tab's keeper as the event loop's does.
        let writer = Arc::new(writer);
        let mut keeper = SessionKeeper::new(Arc::clone(&writer));
        keeper.attach(Arc::clone(&facts));

        facts.withdraw_queue();
        keeper.checkpoint(
            &mut Arc::new(session),
            &claim,
            Some(&HistorySnapshot::new(vec![user_message(0)])),
            SessionMeta::default(),
            TokenUsage::default(),
            Duration::ZERO,
        );
        drop(keeper);
        let stopped = HistorySnapshot::new(vec![user_message(0), user_message(1)]);
        let mut settling = pin!(facts.settle(&stopped));
        assert!(settling.as_mut().now_or_never().is_none(), "{SETTLE_WAITS}");
        assert_eq!(Arc::strong_count(&writer), 1, "{SETTLE_LET_GO}");
        settling.await;

        let saved = StoredSession::load(id, &dir).unwrap();
        assert_eq!(
            message_texts(&saved),
            [msg_text(0), msg_text(1)],
            "{LAST_WORDS}"
        );
        let settled = facts.take_settled().expect(SETTLED_ADOPTED);
        assert_eq!(
            message_texts(&settled),
            message_texts(&saved),
            "{SETTLED_ADOPTED}"
        );
    }

    /// An empty history, like a restore repaired down to nothing, may not
    /// delete the only copy of a transcript, not even one this keeper wrote.
    /// Only an explicit delete takes a session off disk.
    #[test_case(true ; "written_by_this_keeper")]
    #[test_case(false ; "written_before_it")]
    #[tokio::test]
    async fn an_empty_history_does_not_wipe_a_stored_transcript(written_here: bool) {
        let (_tmp, dir) = state_dir();
        let (session, claim) = fresh(&dir);
        let id = session.id;
        let mut session = Arc::new(session);
        let (writer, _warn_rx) = writer(&dir);
        let writer = Arc::new(writer);
        let mut keeper = SessionKeeper::new(Arc::clone(&writer));
        let transcript = HistorySnapshot::new(vec![user_message(0)]);
        if written_here {
            keeper.keep(
                &mut session,
                &claim,
                &transcript,
                SessionMeta::default(),
                TokenUsage::default(),
            );
        } else {
            Arc::make_mut(&mut session).push_message(user_message(0));
            claim.persist(&*session).unwrap();
        }

        keeper.keep(
            &mut session,
            &claim,
            &HistorySnapshot::default(),
            SessionMeta::default(),
            TokenUsage::default(),
        );
        writer.flush().await;

        let stored = StoredSession::load(id, &dir).unwrap();
        assert_eq!(message_texts(&stored), [msg_text(0)], "{NOT_WIPED}");
    }

    /// The user asked for the rewind, so an emptied session leaves disk even
    /// if this keeper never wrote it, as one loaded and rewound before any
    /// turn. One a later turn filled again keeps its file.
    #[test_case(true, true ; "written_by_this_keeper_is_deleted")]
    #[test_case(false, true ; "loaded_and_never_written_here_is_deleted")]
    #[test_case(true, false ; "filled_again_stays")]
    #[tokio::test]
    async fn a_rewind_to_empty_deletes_the_session_whoever_wrote_it(
        written_here: bool,
        emptied: bool,
    ) {
        let (_tmp, dir) = state_dir();
        let (session, claim) = fresh(&dir);
        let id = session.id;
        let mut session = Arc::new(session);
        let (writer, _warn_rx) = writer(&dir);
        let writer = Arc::new(writer);
        let mut keeper = SessionKeeper::new(Arc::clone(&writer));
        if written_here {
            keeper.keep(
                &mut session,
                &claim,
                &HistorySnapshot::new(vec![user_message(0)]),
                SessionMeta::default(),
                TokenUsage::default(),
            );
        } else {
            Arc::make_mut(&mut session).push_message(user_message(0));
            claim.persist(&*session).unwrap();
        }
        writer.flush().await;

        if emptied {
            Arc::make_mut(&mut session).truncate_messages(0);
        }
        keeper.delete_if_emptied(&session, &claim);
        writer.flush().await;

        assert_eq!(
            StoredSession::load(id, &dir).is_ok(),
            !emptied,
            "{EMPTIED_DELETES}"
        );
    }

    /// The client left the session before it heard of a cut that emptied it. A
    /// history that is empty for another reason still wipes nothing.
    #[test_case(true ; "by_a_rewind")]
    #[test_case(false ; "by_a_repair")]
    #[tokio::test]
    async fn a_session_left_as_it_was_emptied(rewound: bool) {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        let writer = Arc::new(writer);
        let (session, claim) = fresh(&dir);
        let id = session.id;
        let facts = host_facts(id, Vec::new(), 0);
        let mut keeper = SessionKeeper::new(Arc::clone(&writer));
        keeper.attach(Arc::clone(&facts));

        facts.withdraw_queue();
        keeper.checkpoint(
            &mut Arc::new(session),
            &claim,
            Some(&HistorySnapshot::new(vec![user_message(0)])),
            SessionMeta::default(),
            TokenUsage::default(),
            Duration::ZERO,
        );
        if rewound {
            facts.observe(&Envelope {
                event: AgentEvent::HistoryCut {
                    keep_through: None,
                    context_size: 0,
                },
                subagent: None,
                run_id: RUNS_FROM,
            });
        }
        facts.settle(&HistorySnapshot::default()).await;

        let is_stored = StoredSession::load(id, &dir).is_ok();
        assert_eq!(is_stored, !rewound, "{EMPTIED_DELETES}");
    }

    /// The tab's stream outlives the runtime, so a measure the old one still
    /// reports must not land on the transcript the new one serves.
    #[test_case(RUNS_FROM, CONTEXT_AFTER ; "its_own_run_measures")]
    #[test_case(RUNS_FROM - 1, CONTEXT_RESUMED ; "an_older_runtime_does_not")]
    fn the_host_measures_only_its_own_runs(run_id: u64, expected: u32) {
        let facts = host_facts(MakiId::generate(), Vec::new(), CONTEXT_RESUMED);

        facts.observe(&compacted(run_id, CONTEXT_AFTER));

        assert_eq!(facts.context_size(), expected, "{STALE_MEASURE}");
    }

    fn fixture_id() -> MakiId {
        FIXTURE_ID.parse().unwrap()
    }

    /// The log's records as written, but for the one value every write moves.
    fn records(log: &str) -> Vec<Value> {
        log.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let mut record: Value = serde_json::from_str(line).unwrap();
                if record["t"] == META_RECORD
                    && let Some(fields) = record.as_object_mut()
                {
                    fields.remove(UPDATED_AT);
                }
                record
            })
            .collect()
    }

    fn assert_fixture_session(session: &StoredSession) {
        assert_eq!(session.title, FIXTURE_TITLE);
        assert_eq!(session.messages().len(), FIXTURE_MESSAGES);
        assert_eq!(session.messages()[0].user_text(), Some(FIXTURE_PROMPT));
        let reply = session.messages().last().unwrap();
        assert_eq!(reply.role, Role::Assistant);
        assert_eq!(reply.first_text_content(), Some(FIXTURE_REPLY));
        let meta = &session.meta;
        assert_eq!(meta.mode, Some(StoredMode::Build));
        assert_eq!(meta.context_size, FIXTURE_CONTEXT);
        assert_eq!(meta.input_draft.as_deref(), Some(FIXTURE_DRAFT));
        assert_eq!(meta.queued_messages, [FIXTURE_QUEUED]);
        assert_eq!(meta.pending_background, [FIXTURE_RECEIPT]);
        assert_eq!(meta.session_rules.len(), 1);
    }

    /// The host writes a session the release build wrote the way it writes a
    /// session it drives: through the keeper, first the full rewrite a new
    /// owner starts with, then the append of a turn whose message `History`
    /// stamped. Every record comes out as the release build wrote it, content
    /// blocks and the header's version included, and the new message carries
    /// only what the release build writes, so the release build resumes it.
    #[tokio::test]
    async fn a_host_written_session_resumes_in_the_release_build() {
        let (_tmp, dir) = state_dir();
        let id = fixture_id();
        let path = sessions_dir(&dir).join(format!("{id}.jsonl"));
        std::fs::create_dir_all(sessions_dir(&dir)).unwrap();
        std::fs::write(&path, RELEASE_FIXTURE).unwrap();
        let (loaded, claim) = StoredSession::claim_and_load(id, &dir).expect(FIXTURE_LOADS);
        assert_fixture_session(&loaded);
        let (meta, usage) = (loaded.meta.clone(), loaded.token_usage);
        let mut history = History::restored(loaded.messages().to_vec());
        let opened = HistorySnapshot::new(history.as_slice().to_vec());
        let mut session = Arc::new(loaded);
        let (writer, warn_rx) = writer(&dir);
        let writer = Arc::new(writer);
        let mut keeper = SessionKeeper::new(Arc::clone(&writer));

        keeper.keep(&mut session, &claim, &opened, meta.clone(), usage);
        writer.flush().await;
        history.push(Message::user(RESUMED_MSG.into()));
        // The opened transcript's epoch, so this write is an append.
        let turn = HistorySnapshot {
            messages: Arc::new(history.as_slice().to_vec()),
            ..opened
        };
        keeper.keep(&mut session, &claim, &turn, meta, usage);
        drop(keeper);
        drain(Arc::into_inner(writer).expect(KEEPER_LET_GO)).await;
        assert!(warn_rx.is_empty());

        let release = records(RELEASE_FIXTURE);
        let last_meta = release.last().cloned().unwrap();
        let mut expected: Vec<Value> = release
            .into_iter()
            .filter(|record| record["t"] != META_RECORD)
            .collect();
        expected.push(last_meta.clone());
        expected.push(json!({
            "t": "msg",
            "d": {
                "role": "user",
                "content": [{"type": "text", "text": RESUMED_MSG}],
                "created_at": history.as_slice().last().unwrap().created_at,
            },
        }));
        expected.push(last_meta);
        let written = records(&std::fs::read_to_string(&path).unwrap());
        assert_eq!(written, expected, "{RELEASE_READS_IT}");

        let reloaded = StoredSession::load(id, &dir).expect(HOST_WRITE_LOADS);
        assert_eq!(
            reloaded.messages(),
            history.as_slice(),
            "{HOST_WRITE_LOADS}"
        );
        assert_eq!(reloaded.meta, session.meta, "{HOST_WRITE_LOADS}");
    }
}
