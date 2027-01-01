//! The one way a session reaches disk: the host decides what a session holds
//! and when it first exists, and every write goes through one writer.
//!
//! [`StorageWriter`] is a coalescing write-behind cache with incremental
//! JSONL persistence. The host posts session snapshots keyed by session id;
//! the writer task drains the newest snapshot of every session per wake and
//! performs O(delta) appends. The ones from right before a cut are written
//! first, or the archive would miss what only they have. Deletes travel
//! through the same per-session slot as saves, so whichever the host asked for
//! last is what reaches disk.
//!
//! Every entry carries the claim it is written under, and the writer holds
//! none of its own. A session stays locked exactly while its owner has it open
//! or a write for it is still queued, so an owner that lets go frees it the
//! moment its last snapshot lands. There is no release message that could
//! overtake that snapshot.
//!
//! A write that failed is tried again on a timer that slows down, until it
//! lands or the writer shuts down and names the session.
//!
//! Only one writer of a process writes at a time, see [`Pen`].
//!
//! Other state files have no session to coalesce under, so they ride the
//! wake itself as one-off jobs and land in the order they were queued.
//!
//! The [`Recorder`] is what writes the sessions of every host, those of a TUI's
//! tabs too. As a session ends it stores what the loop added while it stopped,
//! and the host waits for the disk before it lets go of the session.

mod held;
mod recorder;

use std::collections::{HashMap, HashSet};
use std::fmt::Display;
use std::io;
use std::mem;
use std::process;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use maki_agent::session::{StoreError, StoredSession, save_new, tool_use_ids};
use maki_agent::{AgentEvent, HistorySnapshot};
use maki_config::{Effect, PermissionRule, ToolKey};
use maki_storage::id::MakiId;
use maki_storage::sessions::{
    SessionClaim, SessionError, StoredEffect, StoredRule, StoredSubagent, has_same_head,
};
use maki_storage::{StateDir, StorageError, blocking};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::time::{self, timeout};
use tracing::{error, warn};

use crate::clock::until;

pub use held::{hold_queued_prompts, runs_on_enter};
#[cfg(any(test, feature = "testing"))]
pub use recorder::GAP;
pub(crate) use recorder::WeakRecorder;
pub use recorder::{Draft, Leaving, Recorder, Recording, Taken, Unpriced, Waiting};

pub(crate) const SAVE_FAILED_PREFIX: &str = "Session save failed";
pub(crate) const SAVE_RECOVERED: &str = "Session save recovered";
const OLD_MCP_PREFIX: &str = "mcp:";
const OLD_MCP_SEPARATOR: &str = "__";
/// After a flush the disk rests this many times as long as the flush took, see
/// [`StorageWriter::offer`]. So a slow disk is mostly free for others.
const REST_FACTOR: u32 = 10;
/// One long stall must not keep a session off the disk for minutes.
const MAX_REST: Duration = Duration::from_secs(30);
/// How long a failed write waits for its next try. It doubles with each failure
/// up to [`MAX_RETRY_DELAY`].
const RETRY_DELAY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// A writer holds it from before its first write until after its last. A `/reload` does
/// not wait for a disk that hangs, so it starts a writer while the last one still has
/// work. Without a pen for both, that older work could land on top of what is new.
pub type Pen = Arc<AsyncMutex<()>>;

type SharedQueue = Arc<Mutex<Queue>>;

type DeleteCallback = Box<dyn FnOnce(Result<(), SessionError>) + Send>;

type Job = Box<dyn FnOnce(&StateDir) + Send>;

/// A session with the right to write it.
type Unsaved = (Arc<StoredSession>, SessionClaim);

/// What the disk has yet to get of a session.
struct Save {
    /// The snapshots from right before a cut, oldest first. A cut parks the log
    /// it finds, so what only these have must be in there by then.
    before: Vec<Arc<StoredSession>>,
    session: Arc<StoredSession>,
    claim: SessionClaim,
}

impl Save {
    fn new(session: Arc<StoredSession>, claim: SessionClaim) -> Self {
        Self {
            before: Vec::new(),
            session,
            claim,
        }
    }

    /// Takes the place of `older`, which the disk never got.
    fn follow(&mut self, older: Self) {
        let next = self.before.first().unwrap_or(&self.session);
        let is_cut = next.has_dropped_since(&older.session);
        let older = older
            .before
            .into_iter()
            .chain(is_cut.then_some(older.session));
        self.before.splice(..0, older);
    }

    fn unsaved(&self) -> Unsaved {
        (Arc::clone(&self.session), self.claim.clone())
    }

    /// What landed does not go out again if the rest fails.
    fn persist(&mut self) -> Result<(), SessionError> {
        while let Some(oldest) = self.before.first() {
            self.claim.persist_before_cut(&**oldest)?;
            self.before.remove(0);
        }
        self.claim.persist(&*self.session)
    }
}

enum Wake {
    /// Something is to go at once.
    Write,
    /// The same, and what failed is tried again. With whom to tell, once it is
    /// done, which sessions it still owes.
    Flush(oneshot::Sender<Vec<MakiId>>),
    /// The same for the last time, whoever still holds the writer.
    Stop(oneshot::Sender<Vec<MakiId>>),
    /// Something may go once the disk had its rest.
    Offer,
    Run(Job),
}

#[derive(Default)]
struct Queue {
    pending: HashMap<MakiId, Entry>,
    /// The saves a flush took and is not done with.
    writing: HashMap<MakiId, Unsaved>,
    /// The saves that failed, until they are due again. One with something newer
    /// in `pending` is not in here.
    failed: HashMap<MakiId, Save>,
    /// The sessions somebody was told of as unsaved, see [`StorageWriter::part`].
    told: HashSet<MakiId>,
    /// See [`StorageWriter::tell`].
    listeners: HashMap<MakiId, UnboundedSender<String>>,
}

impl Queue {
    fn owed(&self) -> Vec<MakiId> {
        let pending = self.pending.iter();
        let saves = pending.filter(|(_, entry)| matches!(entry, Entry::Save(_)));
        let saves = saves.map(|(id, _)| id).chain(self.failed.keys());
        let owed: HashSet<&MakiId> = saves.chain(self.writing.keys()).collect();
        owed.into_iter().copied().collect()
    }

    fn take(&mut self, retries: bool) -> HashMap<MakiId, Entry> {
        let mut batch = mem::take(&mut self.pending);
        if retries {
            let failed = self.failed.drain();
            batch.extend(failed.map(|(id, save)| (id, Entry::Save(save))));
        }
        let saves = batch.iter().filter_map(|(id, entry)| match entry {
            Entry::Save(save) => Some((*id, save.unsaved())),
            Entry::Delete(_) => None,
        });
        self.writing = saves.collect();
        batch
    }

    fn unsaved(&self, id: MakiId) -> Option<Unsaved> {
        match self.pending.get(&id) {
            Some(Entry::Save(save)) => Some(save.unsaved()),
            Some(Entry::Delete(_)) => None,
            None => {
                let failed = self.failed.get(&id).map(Save::unsaved);
                failed.or_else(|| self.writing.get(&id).cloned())
            }
        }
    }
}

/// One slot per session, holding whatever the host asked for last. Deletes
/// used to ride a side channel, where a flush queued before a delete could
/// drain a save enqueued after it, so the delete unlinked a session the host
/// had just saved.
enum Entry {
    Save(Save),
    Delete(Delete),
}

#[derive(Default)]
struct Delete {
    /// The claim when the caller holds one. Acquiring it again here would
    /// conflict with that holder, since a lock is per open file.
    claim: Option<SessionClaim>,
    /// Whoever asked, each of which gets its answer.
    done: Vec<DeleteCallback>,
    /// The save it took the place of, which goes out if the delete is refused.
    replaced: Option<Save>,
}

/// One let go without [`Self::shutdown`] still drains what was queued, as long as the
/// runtime lives.
pub struct StorageWriter {
    queue: SharedQueue,
    wake: UnboundedSender<Wake>,
}

impl StorageWriter {
    /// Spawns the writer task, so it needs a runtime.
    pub fn new(dir: StateDir, warn_tx: UnboundedSender<String>) -> Self {
        Self::with_pen(Pen::default(), dir, warn_tx)
    }

    /// [`Self::new`] for one that takes over from another, under the pen of both.
    pub fn with_pen(pen: Pen, dir: StateDir, warn_tx: UnboundedSender<String>) -> Self {
        let queue: SharedQueue = Arc::default();
        let writer_queue = Arc::clone(&queue);
        let (wake, mut wake_rx) = unbounded_channel::<Wake>();

        tokio::spawn(async move {
            let _pen = pen.lock_owned().await;
            let mut writer = Writer {
                dir,
                warn_tx,
                failing: HashSet::new(),
                wrote: Duration::ZERO,
                rests_until: time::Instant::now(),
                retry_delay: RETRY_DELAY,
                retry_at: None,
            };
            // When what was offered may go, once the disk had its rest.
            let mut offered: Option<time::Instant> = None;
            let told = loop {
                let due = offered.into_iter().chain(writer.retry_at).min();
                let wake = tokio::select! {
                    biased;
                    wake = wake_rx.recv() => match wake {
                        Some(wake) => wake,
                        None => break None,
                    },
                    () = until(due) => Wake::Write,
                };
                let told = match wake {
                    Wake::Offer if writer.rests_until > time::Instant::now() => {
                        offered = Some(writer.rests_until);
                        continue;
                    }
                    Wake::Run(job) => {
                        let dir = writer.dir.clone();
                        blocking(move || job(&dir)).await;
                        continue;
                    }
                    Wake::Offer | Wake::Write => None,
                    Wake::Flush(told) => Some(told),
                    Wake::Stop(told) => break Some(told),
                };
                let is_due = |at| at <= time::Instant::now();
                let retries = told.is_some() || writer.retry_at.is_some_and(is_due);
                offered = None;
                writer = writer.flushed(&writer_queue, retries).await;
                if let Some(told) = told {
                    let _ = told.send(writer.failing.iter().copied().collect());
                }
            };
            let writer = writer.flushed(&writer_queue, true).await;
            if let Some(told) = told {
                let _ = told.send(writer.failing.into_iter().collect());
            }
        });

        Self { queue, wake }
    }

    /// Writes the session at once.
    pub fn send(&self, session: Arc<StoredSession>, claim: SessionClaim) {
        self.save(Save::new(session, claim), Wake::Write);
    }

    /// Writes the session once the disk had its rest from the last flush, or
    /// with the first flush before that. For a caller that comes back often, so
    /// a slow disk is not kept busy.
    pub fn offer(&self, session: Arc<StoredSession>, claim: SessionClaim) {
        self.save(Save::new(session, claim), Wake::Offer);
    }

    /// Writes at once what [`Self::offer`] left waiting.
    pub fn hurry(&self) {
        let _ = self.wake.send(Wake::Write);
    }

    fn save(&self, mut save: Save, wake: Wake) {
        let id = save.session.id;
        {
            let mut queue = lock(&self.queue);
            let failed = queue.failed.remove(&id).map(Entry::Save);
            if let Some(Entry::Save(older)) = queue.pending.remove(&id).or(failed) {
                save.follow(older);
            }
            queue.pending.insert(id, Entry::Save(save));
        }
        let _ = self.wake.send(wake);
    }

    /// Delete a session's files on the writer task; `done` fires there, so
    /// callers never block on disk. Deleting a session that was never written
    /// reports success, and a save enqueued afterwards supersedes the delete.
    /// A caller with the session open passes its claim. Any other session is
    /// claimed here and refused if another process has it, so a live session
    /// is never deleted from under its owner. A save it replaced in the queue
    /// still lands if the delete fails.
    pub fn delete(
        &self,
        id: MakiId,
        claim: Option<SessionClaim>,
        done: impl FnOnce(Result<(), SessionError>) + Send + 'static,
    ) {
        {
            let mut queue = lock(&self.queue);
            let failed = queue.failed.remove(&id);
            let mut delete = match queue.pending.remove(&id) {
                Some(Entry::Delete(delete)) => delete,
                Some(Entry::Save(save)) => Delete {
                    replaced: Some(save),
                    ..Delete::default()
                },
                None => Delete {
                    replaced: failed,
                    ..Delete::default()
                },
            };
            delete.claim = claim.or(delete.claim.take());
            delete.done.push(Box::new(done));
            queue.pending.insert(id, Entry::Delete(delete));
        }
        if self.wake.send(Wake::Write).is_err() {
            let unsent = lock(&self.queue).pending.remove(&id);
            if let Some(Entry::Delete(delete)) = unsent {
                for done in delete.done {
                    done(Err(writer_gone()));
                }
            }
        }
    }

    /// Runs `job` on the writer task after every job queued before it, and
    /// before [`Self::shutdown`] returns.
    pub fn persist(&self, job: impl FnOnce(&StateDir) + Send + 'static) {
        let _ = self.wake.send(Wake::Run(Box::new(job)));
    }

    /// The sessions with a save still on its way to the disk.
    pub fn owed(&self) -> Vec<MakiId> {
        lock(&self.queue).owed()
    }

    /// Whether this one has.
    pub fn owes(&self, id: MakiId) -> bool {
        self.owed().contains(&id)
    }

    /// The session `id` as the disk has yet to get it, `None` once the file has all of it.
    /// Whoever opens it again in this process takes this and not the file, which is older or
    /// not there. The claim comes with it, since nobody else gets one until then.
    pub(crate) fn unsaved(&self, id: MakiId) -> Option<Unsaved> {
        lock(&self.queue).unsaved(id)
    }

    /// The host of the session `id` hears from here on that a write of it failed and that it
    /// works again, for as long as it listens. What nobody listens for goes to the channel
    /// the writer was made with.
    pub(crate) fn tell(&self, id: MakiId) -> UnboundedReceiver<String> {
        let (tell, told) = unbounded_channel();
        let mut queue = lock(&self.queue);
        queue.listeners.retain(|_, listener| !listener.is_closed());
        queue.listeners.insert(id, tell);
        told
    }

    /// Resolves once everything queued before the call was tried, and what
    /// failed before was tried again, with the sessions that still are not on
    /// disk. Not the last try, [`Self::shutdown`] is. The wait borrows nothing,
    /// so a caller can let go of the writer before it waits, and never holds up
    /// the owner's shutdown.
    pub fn flush(&self) -> impl Future<Output = Vec<MakiId>> + Send + 'static + use<> {
        let (done, flushed) = oneshot::channel();
        // Fails without a writer task, and then so does the wait.
        let _ = self.wake.send(Wake::Flush(done));
        let queue = Arc::clone(&self.queue);
        async move { flushed.await.unwrap_or_else(|_| lock(&queue).owed()) }
    }

    /// Flushes for an owner whose session `id` ended, and shuts the writer down
    /// for the last one. Waits no longer than `limit`. Returns the sessions
    /// whose last write is still owed and that no other owner was told of:
    /// `id`, or what is left with the last owner.
    pub async fn part(self: Arc<Self>, id: Option<MakiId>, limit: Duration) -> Vec<MakiId> {
        let deadline = time::Instant::now() + limit;
        let queue = Arc::clone(&self.queue);
        let flushed = timeout(limit, self.flush()).await;
        let mut owed = match Arc::into_inner(self) {
            Some(writer) => {
                let left = deadline.saturating_duration_since(time::Instant::now());
                writer.shutdown(left).await
            }
            None => {
                let mut owed = flushed.unwrap_or_else(|_| lock(&queue).owed());
                owed.retain(|owed| Some(*owed) == id);
                owed
            }
        };
        let told = &mut lock(&queue).told;
        owed.retain(|id| told.insert(*id));
        owed
    }

    /// Returns the sessions whose last write never reached disk. The caller
    /// reports them, since the screen is still up here. A writer that is not done by
    /// `limit` goes on until it is, and the next one waits for it, see [`Pen`].
    #[must_use]
    pub async fn shutdown(&self, limit: Duration) -> Vec<MakiId> {
        let (done, drained) = oneshot::channel();
        // Fails without a writer task, and then so does the wait.
        let _ = self.wake.send(Wake::Stop(done));
        match timeout(limit, drained).await {
            Ok(Ok(failing)) => failing,
            // The rest of the shutdown still has to run, so a writer that died
            // or hangs is no failure of it. What it left behind is named.
            Ok(Err(_)) => {
                warn!("storage writer stopped before it drained");
                self.owed()
            }
            Err(_) => {
                warn!("storage writer did not drain within {limit:?}");
                self.owed()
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
    /// How long the flush was at its writes.
    wrote: Duration,
    /// When [`StorageWriter::offer`] may write again.
    rests_until: time::Instant,
    /// What the next failure waits for its retry.
    retry_delay: Duration,
    /// When the writes that failed are tried again although nobody asks.
    retry_at: Option<time::Instant>,
}

impl Writer {
    /// The session files are written by sync code, so a whole flush is one
    /// hop to the blocking pool. A save that failed goes along only with
    /// `retries`, or it would slow down every write of a healthy session.
    async fn flushed(mut self, queue: &SharedQueue, retries: bool) -> Self {
        let batch = lock(queue).take(retries);
        if !batch.is_empty() {
            let queue = Arc::clone(queue);
            self = blocking(move || {
                self.flush(&queue, batch);
                self
            })
            .await;
        }
        let now = time::Instant::now();
        let rest = mem::take(&mut self.wrote).saturating_mul(REST_FACTOR);
        self.rests_until = self.rests_until.max(now + rest.min(MAX_REST));
        if self.failing.is_empty() {
            self.retry_delay = RETRY_DELAY;
            self.retry_at = None;
        } else if retries || self.retry_at.is_none() {
            self.retry_at = Some((now + self.retry_delay).max(self.rests_until));
            self.retry_delay = (self.retry_delay * 2).min(MAX_RETRY_DELAY);
        }
        self
    }

    fn flush(&mut self, queue: &Mutex<Queue>, batch: HashMap<MakiId, Entry>) {
        for (id, entry) in batch {
            match entry {
                Entry::Save(save) => self.save(queue, id, save),
                Entry::Delete(delete) => self.delete(queue, id, delete),
            }
        }
    }

    fn save(&mut self, queue: &Mutex<Queue>, id: MakiId, mut save: Save) {
        let started = time::Instant::now();
        #[cfg(test)]
        tests::wait_while_held(id);
        let result = save.persist();
        self.wrote += started.elapsed();
        {
            let mut queue = lock(queue);
            let queue = &mut *queue;
            // `checkpoint` never resends an unchanged revision, so a dropped
            // snapshot would miss disk for good. A newer op wins, but for what
            // only a cut took out of it, and the shutdown flush is the last
            // retry. The claim stays queued with it, so the session stays
            // locked while a write is owed.
            match (&result, queue.pending.get_mut(&id)) {
                (Ok(()), _) => {
                    drop(save);
                    queue.told.remove(&id);
                }
                (Err(_), Some(Entry::Save(newer))) => newer.follow(save),
                (Err(_), Some(Entry::Delete(delete))) => {
                    delete.replaced.get_or_insert(save);
                }
                (Err(_), None) => {
                    queue.failed.insert(id, save);
                }
            }
            // Last, so the claim is free as soon as nobody is handed the session any more.
            queue.writing.remove(&id);
        }
        self.report(queue, id, result);
    }

    fn delete(&mut self, queue: &Mutex<Queue>, id: MakiId, delete: Delete) {
        let Delete {
            claim,
            done,
            replaced,
        } = delete;
        // Each caller has a delete of its own, since an error has one owner.
        let removed: Vec<_> = done
            .iter()
            .map(|_| self.remove(id, claim.as_ref(), replaced.as_ref()))
            .collect();
        match replaced {
            Some(save) if removed.iter().all(Result::is_err) => self.save(queue, id, save),
            _ => {
                self.failing.remove(&id);
            }
        }
        for (done, removed) in done.into_iter().zip(removed) {
            done(removed);
        }
    }

    /// The claim of the save it `replaced` will do, unless the session is still
    /// open under it.
    fn remove(
        &self,
        id: MakiId,
        claim: Option<&SessionClaim>,
        replaced: Option<&Save>,
    ) -> Result<(), SessionError> {
        let claim = match (claim, replaced) {
            (Some(claim), _) => claim.clone(),
            (None, Some(save)) if save.claim.is_shared() => {
                let owner = Some(process::id());
                return Err(SessionError::Busy { id, owner });
            }
            (None, Some(save)) => save.claim.clone(),
            (None, None) => SessionClaim::acquire(id, &self.dir)?,
        };
        match StoredSession::delete(&claim, &self.dir) {
            Err(e) if e.is_not_found() => Ok(()),
            result => result,
        }
    }

    fn report(&mut self, queue: &Mutex<Queue>, id: MakiId, result: Result<(), SessionError>) {
        let news = match result {
            Ok(()) => self.failing.remove(&id).then(|| SAVE_RECOVERED.to_string()),
            Err(e) => {
                warn!(error = %e, %id, "session write failed");
                self.failing
                    .insert(id)
                    .then(|| format!("{SAVE_FAILED_PREFIX}: {e}"))
            }
        };
        let Some(news) = news else {
            return;
        };
        let listener = lock(queue).listeners.get(&id).cloned();
        let untold = match listener {
            Some(listener) => listener.send(news).err().map(|unheard| unheard.0),
            None => Some(news),
        };
        if let Some(news) = untold {
            let _ = self.warn_tx.send(news);
        }
    }
}

/// The one content check. A session is written only while this holds, so
/// the picker and `--continue` never offer an empty one. The shutdown report
/// asks the same question, so the report and the disk never disagree.
pub fn session_has_content(session: &StoredSession) -> bool {
    !session.messages().is_empty()
}

/// Takes the calls a cut dropped out of `session`, with all that hung off them:
/// their state, their subagents, and the answers they were still owed. `roots`
/// stay, see [`unnamed_tasks`].
pub(crate) fn remove_calls(
    session: &mut StoredSession,
    gone: &HashSet<String>,
    roots: Vec<String>,
) {
    session
        .meta
        .pending_background
        .retain(|id| !gone.contains(id));
    session.prune_orphans(roots, tool_use_ids);
}

/// The stored tasks whose call neither the chat nor a stored transcript names,
/// for a cut to keep. A plugin runs one beside the chat, a compaction took the
/// call of another while it ran, and an older build stored a nested one without
/// its owner, which nobody can tell any more.
///
/// Ask before the cut: a task whose call it takes is named until then, or in
/// `gone` if the session has not heard of the call. `plugin` is no help, since
/// older hosts stored it for every subagent.
pub fn unnamed_tasks(session: &StoredSession, gone: &HashSet<String>) -> Vec<String> {
    let transcripts = session.subagent_messages().values();
    let messages = session.messages().iter();
    let named: HashSet<String> = messages
        .chain(transcripts.flat_map(|transcript| transcript.iter()))
        .flat_map(tool_use_ids)
        .collect();
    let is_named = |task: &StoredSubagent| {
        let call = task.parent_call.as_ref().unwrap_or(&task.tool_use_id);
        named.contains(call) || gone.contains(call)
    };
    let tasks = session.subagents().iter();
    tasks
        .filter(|task| !is_named(task))
        .map(|task| task.tool_use_id.clone())
        .collect()
}

/// The [`unnamed_tasks`] to spare as `session` adopts `next`. None for one that
/// only grew, which prunes nothing. A mirror can show a cut before its owner heard
/// of it, and adopting that spares them all, as the cut does. A compaction takes
/// what a plugin finished beside the chat, but no task that may still be in it.
fn spared_tasks(
    session: &StoredSession,
    next: &HistorySnapshot,
    gone: &HashSet<String>,
) -> Vec<String> {
    if Arc::ptr_eq(session.shared_messages(), &next.messages) {
        return Vec::new();
    }
    let (held, next) = (session.messages(), &next.messages);
    let is_compacted = !has_same_head(held, next);
    if !is_compacted && next.len() >= held.len() {
        return Vec::new();
    }
    let mut spared = unnamed_tasks(session, gone);
    if is_compacted {
        let tasks = session.subagents().iter();
        let ownerless = tasks.filter(|task| task.plugin.is_none() && task.parent_call.is_none());
        let ownerless: HashSet<&String> = ownerless.map(|task| &task.tool_use_id).collect();
        spared.retain(|id| ownerless.contains(id));
    }
    spared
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

/// The other way round. A rule whose tool nobody can read is left out.
pub fn rules_from_stored(stored: &[StoredRule]) -> Vec<PermissionRule> {
    let rules = stored.iter().filter_map(|rule| {
        let tool = stored_tool(&rule.tool)
            .inspect_err(|error| match rule.effect {
                StoredEffect::Allow => warn!(key = %rule.tool, %error, "a stored rule is left out"),
                StoredEffect::Deny => error!(
                    key = %rule.tool,
                    %error,
                    "a stored DENY rule is left out, add it to permissions.toml again"
                ),
            })
            .ok()?;
        Some(PermissionRule {
            tool,
            scope: rule.scope.clone(),
            effect: match rule.effect {
                StoredEffect::Allow => Effect::Allow,
                StoredEffect::Deny => Effect::Deny,
            },
        })
    });
    rules.collect()
}

/// Older builds stored an MCP tool as `mcp:server__tool`.
fn stored_tool(key: &str) -> Result<ToolKey, impl Display> {
    let of_mcp = key.strip_prefix(OLD_MCP_PREFIX);
    match of_mcp.and_then(|key| key.split_once(OLD_MCP_SEPARATOR)) {
        Some((server, tool)) => ToolKey::parse(&format!("{server}.{tool}")),
        None => ToolKey::parse(key),
    }
}

/// What the transcript measures after `event` of the root session. Every
/// change to it ends a turn, a compaction, a run or a rewind, and each of
/// those reports it.
fn measured(event: &AgentEvent) -> Option<u32> {
    Some(match event {
        AgentEvent::TurnComplete(turn) => turn
            .context_size
            .unwrap_or_else(|| u32::try_from(turn.usage.context_tokens()).unwrap_or(u32::MAX)),
        AgentEvent::CompactionDone {
            context_size_after, ..
        } => *context_size_after,
        AgentEvent::Done { context_size, .. } | AgentEvent::HistoryCut { context_size, .. } => {
            *context_size
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::LazyLock;
    use std::sync::mpsc as std_mpsc;

    use maki_agent::ToolOutput;
    use maki_providers::Message;
    use maki_storage::model::{persist_model, push_recent, read_model, read_recents};
    use maki_storage::sessions::{ARCHIVE_DIR, SESSIONS_DIR};
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::runtime::Runtime;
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
    pub(super) const NOT_ARCHIVED: &str = "what a cut drops must be in the archive";
    /// An unknown block in a message, and an unknown record.
    const NEWER_RECORDS: &str = concat!(
        r#"{"t":"msg","d":{"role":"user","content":[{"type":"hologram","payload":[1]}]}}"#,
        "\n",
        r#"{"t":"hologram","d":{"payload":[2]}}"#,
        "\n",
    );
    const RESTED: &str = "an offer must wait until the disk had its rest";
    const URGENT: &str = "what is asked for at once must not wait for the disk to rest";
    const OWED: &str = "a flush must name the sessions it still owes";
    const STILL_HELD: &str = "the write was not held up";
    const NAMED_ONCE: &str = "a session that ends unsaved is named once, whoever ends with it";
    const NEWEST: &str = "what a writer still has to do goes ahead of the next one's";
    const NOT_HANDED_OUT: &str = "a session is in its file or with the writer, never in neither";
    const NOT_DUE: &str = "a failed save waits for its turn, or for something new";
    const BOTH_ANSWERED: &str = "each caller of a delete must hear how it went";
    const SAVE_LOST: &str = "only a delete that went through may drop a save";
    pub(super) const SLOW_FLUSH: Duration = Duration::from_secs(1);
    const HUNG_FLUSH: Duration = Duration::from_secs(3_600);
    const A_MOMENT: Duration = Duration::from_millis(1);
    const LONG_OUTAGE: Duration = Duration::from_secs(600);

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

    type Hold = (oneshot::Sender<()>, std_mpsc::Receiver<()>);

    /// The sessions whose next write waits until the test lets it go on, and
    /// whom to tell that it got there.
    static HELD: LazyLock<Mutex<HashMap<MakiId, Hold>>> = LazyLock::new(Mutex::default);

    pub(super) fn wait_while_held(id: MakiId) {
        let held = lock(&HELD).remove(&id);
        if let Some((began, release)) = held {
            let _ = began.send(());
            let _ = release.recv();
        }
    }

    /// A disk that takes `held` for a write, by the paused clock. Returns once it
    /// is done.
    pub(super) async fn stall(writer: &StorageWriter, dir: &StateDir, held: Duration) {
        let (_, release) = hold(writer, dir).await;
        time::advance(held).await;
        drop(release);
        written(writer).await;
    }

    /// The disk is at a write until the sender drops. Returns whose it is too.
    async fn hold(writer: &StorageWriter, dir: &StateDir) -> (MakiId, std_mpsc::Sender<()>) {
        let (session, claim) = with_a_message(dir);
        (session.id, hold_at(writer, session, claim).await)
    }

    /// The same at the write of this session.
    async fn hold_at(
        writer: &StorageWriter,
        session: Arc<StoredSession>,
        claim: SessionClaim,
    ) -> std_mpsc::Sender<()> {
        let (release, held) = std_mpsc::channel::<()>();
        let (began, begun) = oneshot::channel();
        lock(&HELD).insert(session.id, (began, held));
        writer.send(session, claim);
        begun.await.expect(STILL_HELD);
        release
    }

    fn sorted(mut ids: Vec<MakiId>) -> Vec<MakiId> {
        ids.sort_unstable_by_key(MakiId::to_string);
        ids
    }

    /// Resolves with the answer to a delete by somebody who holds no claim.
    fn deleted(writer: &StorageWriter, id: MakiId) -> oneshot::Receiver<Result<(), SessionError>> {
        let (done, answer) = oneshot::channel();
        writer.delete(id, None, move |result| {
            let _ = done.send(result);
        });
        answer
    }

    /// The writer got to everything asked of it by now, and did what it does not
    /// hold back.
    async fn written(writer: &StorageWriter) {
        let (done, reached) = oneshot::channel();
        writer.persist(move |_| {
            let _ = done.send(());
        });
        reached.await.expect(WRITER_GONE);
    }

    fn with_a_message(dir: &StateDir) -> (Arc<StoredSession>, SessionClaim) {
        let (mut session, claim) = fresh(dir);
        session.push_message(user_message(0));
        (Arc::new(session), claim)
    }

    /// The rest is many times what the last flush took, but never so long that a
    /// single stall keeps a session off the disk for minutes.
    #[test_case(SLOW_FLUSH, SLOW_FLUSH * REST_FACTOR ; "slow_disk")]
    #[test_case(HUNG_FLUSH, MAX_REST ; "one_long_stall")]
    #[tokio::test(start_paused = true)]
    async fn an_offer_waits_for_the_disk_to_rest(flush: Duration, rest: Duration) {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        stall(&writer, &dir, flush).await;
        let offers = [with_a_message(&dir), with_a_message(&dir)];
        let ids = [offers[0].0.id, offers[1].0.id];
        let stored = |id: &MakiId| StoredSession::exists(*id, &dir);
        for (session, claim) in offers {
            writer.offer(session, claim);
        }

        time::sleep(rest - A_MOMENT).await;
        written(&writer).await;
        assert!(!ids.iter().any(stored), "{RESTED}");
        time::sleep(A_MOMENT * 2).await;
        written(&writer).await;
        assert!(ids.iter().all(stored), "{RESTED}");
    }

    #[derive(Clone, Copy)]
    enum Urgent {
        Send,
        Hurry,
        Flush,
    }

    #[test_case(Urgent::Send ; "a_send")]
    #[test_case(Urgent::Hurry ; "a_hurry")]
    #[test_case(Urgent::Flush ; "a_flush")]
    #[tokio::test(start_paused = true)]
    async fn what_is_urgent_takes_the_offers_along(urgent: Urgent) {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        stall(&writer, &dir, SLOW_FLUSH).await;
        let (session, claim) = with_a_message(&dir);
        let id = session.id;
        writer.offer(session, claim);

        let asked = time::Instant::now();
        match urgent {
            Urgent::Send => {
                let (session, claim) = with_a_message(&dir);
                writer.send(session, claim);
            }
            Urgent::Hurry => writer.hurry(),
            Urgent::Flush => assert!(writer.flush().await.is_empty()),
        }
        written(&writer).await;
        assert!(StoredSession::exists(id, &dir), "{URGENT}");
        assert_eq!(asked.elapsed(), Duration::ZERO, "{URGENT}");
    }

    /// Nobody writes the session again and nobody flushes. The tries get rarer
    /// while the disk is sick, but never so rare that a disk that works again
    /// waits for long, and only the first one warns.
    #[test_case(Duration::ZERO, RETRY_DELAY ; "a_hiccup")]
    #[test_case(LONG_OUTAGE, MAX_RETRY_DELAY ; "a_long_outage")]
    #[tokio::test(start_paused = true)]
    async fn a_failed_write_is_tried_again_on_its_own(outage: Duration, wait: Duration) {
        let (_tmp, dir) = state_dir();
        let (writer, mut warn_rx) = writer(&dir);
        let (session, claim) = with_a_message(&dir);
        let id = session.id;
        let blocker = block_log(&dir, id);
        writer.send(session, claim);
        let warning = next_warning(&mut warn_rx).await;
        assert!(warning.starts_with(SAVE_FAILED_PREFIX), "{warning}");

        time::sleep(outage).await;
        written(&writer).await;
        assert!(warn_rx.is_empty());
        std::fs::remove_dir(blocker).unwrap();
        time::sleep(wait + A_MOMENT).await;
        written(&writer).await;

        assert_eq!(warn_rx.try_recv().unwrap(), SAVE_RECOVERED);
        assert!(StoredSession::exists(id, &dir));
    }

    /// A session can end long before its host does, with its last write owed.
    #[tokio::test]
    async fn a_flush_names_what_it_still_owes() {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        let (sick, sick_claim) = with_a_message(&dir);
        let (sound, sound_claim) = with_a_message(&dir);
        let id = sick.id;
        let blocker = block_log(&dir, id);
        writer.send(sick, sick_claim);
        writer.send(sound, sound_claim);
        assert_eq!(writer.flush().await, [id], "{OWED}");

        std::fs::remove_dir(blocker).unwrap();
        assert!(writer.flush().await.is_empty(), "{OWED}");
    }

    /// The process does not wait for a disk that hangs, but it says what that
    /// disk never took.
    #[tokio::test]
    async fn a_writer_that_hangs_at_shutdown_names_what_it_owes() {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        let (held, release) = hold(&writer, &dir).await;
        let (session, claim) = with_a_message(&dir);
        let id = session.id;
        writer.send(session, claim);

        let unsaved = writer.shutdown(Duration::ZERO).await;
        drop(release);
        assert_eq!(
            sorted(unsaved),
            sorted(vec![held, id]),
            "{REPORTED_UNSAVED}"
        );
    }

    /// What a writer has yet to do as its disk hangs.
    #[derive(Clone, Copy, PartialEq)]
    enum Left {
        /// It hangs at this one.
        Begun,
        Save,
        /// A save, and what only the archive gets.
        Cut,
        Delete,
    }

    /// A `/reload` gives up on a disk that hangs and goes on from memory, so all the last
    /// writer has left is older than what the next one gets. It still has to land, or the
    /// archive would miss what a cut dropped.
    #[test_case(Left::Begun ; "a_save_it_is_at")]
    #[test_case(Left::Save ; "a_save")]
    #[test_case(Left::Cut ; "a_cut")]
    #[test_case(Left::Delete ; "a_delete")]
    #[tokio::test(start_paused = true)]
    async fn a_writer_never_writes_over_the_next_one(left: Left) {
        let (_tmp, dir) = state_dir();
        let pen = Pen::default();
        let writer = || StorageWriter::with_pen(pen.clone(), dir.clone(), unbounded_channel().0);
        // The clock stands still while a write is under way in its own runtime.
        let elsewhere = Runtime::new().unwrap();
        let last = {
            let _there = elsewhere.enter();
            writer()
        };
        let (session, claim) = with_a_message(&dir);
        let mut session = StoredSession::clone(&session);
        let snapshot = Arc::new(session.clone());
        let release = match left {
            Left::Begun => hold_at(&last, snapshot, claim.clone()).await,
            Left::Save | Left::Cut | Left::Delete => {
                let (_, release) = hold(&last, &dir).await;
                last.send(snapshot, claim.clone());
                release
            }
        };
        if left == Left::Cut {
            session.replace_messages(vec![user_message(1)]);
            last.send(Arc::new(session.clone()), claim.clone());
        }
        if left == Left::Delete {
            last.delete(session.id, Some(claim.clone()), |_| {});
        }
        assert!(!last.shutdown(Duration::ZERO).await.is_empty());

        let next = writer();
        session.push_message(Message::user(RESUMED_MSG.into()));
        next.send(Arc::new(session.clone()), claim);
        let early = timeout(DRAIN_TIMEOUT, next.flush()).await;
        drop(release);
        last.wake.closed().await;
        assert!(next.flush().await.is_empty(), "{OWED}");

        let stored = StoredSession::load(session.id, &dir).unwrap();
        assert_eq!(message_texts(&stored), message_texts(&session), "{NEWEST}");
        assert!(early.is_err(), "{NEWEST}");
        let windows = StoredSession::archive_windows(session.id, &dir);
        assert_eq!(
            windows.len(),
            usize::from(left == Left::Cut),
            "{NOT_ARCHIVED}"
        );
        elsewhere.shutdown_background();
    }

    /// Each session is named once, by its own owner while the host goes on and
    /// by the last one for the rest, on a disk that fails or hangs.
    #[test_case(false ; "failing")]
    #[test_case(true ; "hanging")]
    #[tokio::test]
    async fn an_owner_that_leaves_names_what_is_owed_once(hangs: bool) {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        let writer = Arc::new(writer);
        let (sick, claim) = with_a_message(&dir);
        let id = sick.id;
        block_log(&dir, id);
        writer.send(sick, claim);
        assert_eq!(writer.flush().await, [id]);
        let mut last = Vec::new();
        let mut _held = None;
        let mut limit = DRAIN_TIMEOUT;
        if hangs {
            let (held, release) = hold(&writer, &dir).await;
            last.push(held);
            _held = Some(release);
            limit = Duration::ZERO;
        }
        let another = MakiId::generate();

        let part = |writer: &Arc<StorageWriter>, id| Arc::clone(writer).part(Some(id), limit);
        assert!(part(&writer, another).await.is_empty(), "{NAMED_ONCE}");
        assert_eq!(part(&writer, id).await, [id], "{NAMED_ONCE}");
        assert_eq!(
            writer.part(Some(another), limit).await,
            last,
            "{NAMED_ONCE}"
        );
    }

    /// A session that keeps failing is a full write each time, which would slow
    /// down all the others. It gets another try when it is due, however often
    /// others write, or at once with something new to say.
    #[test_case(true ; "with_something_new")]
    #[test_case(false ; "with_nothing_new")]
    #[tokio::test(start_paused = true)]
    async fn a_failed_save_waits_until_it_is_due(is_newer: bool) {
        let (_tmp, dir) = state_dir();
        let (writer, mut warn_rx) = writer(&dir);
        let (sick, sick_claim) = with_a_message(&dir);
        let id = sick.id;
        let blocker = block_log(&dir, id);
        writer.send(Arc::clone(&sick), sick_claim.clone());
        next_warning(&mut warn_rx).await;
        std::fs::remove_dir(blocker).unwrap();
        if is_newer {
            writer.offer(sick, sick_claim);
        }

        let step = RETRY_DELAY / 4;
        for _ in 0..3 {
            time::sleep(step).await;
            let (sound, claim) = with_a_message(&dir);
            writer.send(sound, claim);
            written(&writer).await;
            assert_eq!(StoredSession::exists(id, &dir), is_newer, "{NOT_DUE}");
        }
        time::sleep(step + A_MOMENT).await;
        written(&writer).await;
        assert!(StoredSession::exists(id, &dir), "{NOT_DUE}");
    }

    /// A delete that waits for a lock keeps the disk no busier than one that does
    /// not.
    #[tokio::test(start_paused = true)]
    async fn only_a_write_earns_the_disk_a_rest() {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        let (release, held) = std_mpsc::channel::<()>();
        let (began, begun) = oneshot::channel();
        writer.delete(MakiId::generate(), None, move |_| {
            let _ = began.send(());
            let _ = held.recv();
        });
        begun.await.expect(STILL_HELD);
        time::advance(SLOW_FLUSH).await;
        drop(release);
        let (session, claim) = with_a_message(&dir);
        let id = session.id;
        writer.offer(session, claim);
        written(&writer).await;

        assert!(StoredSession::exists(id, &dir), "{RESTED}");
    }

    /// The second caller is told the same as the first.
    #[tokio::test]
    async fn two_deletes_of_one_session_both_get_an_answer() {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        let (session, claim) = with_a_message(&dir);
        let id = session.id;
        writer.send(session, claim);
        writer.flush().await;
        let (_, release) = hold(&writer, &dir).await;
        let answers = [deleted(&writer, id), deleted(&writer, id)];
        drop(release);

        for answer in answers {
            assert!(answer.await.expect(BOTH_ANSWERED).is_ok());
        }
        assert!(!StoredSession::exists(id, &dir));
    }

    /// The save the delete took the place of goes out if the session is still
    /// open, and is dropped with the session if nobody has it.
    #[test_case(true, true ; "failed_and_open")]
    #[test_case(true, false ; "failed_and_let_go")]
    #[test_case(false, true ; "queued_and_open")]
    #[test_case(false, false ; "queued_and_let_go")]
    #[tokio::test]
    async fn a_refused_delete_loses_no_save(has_failed: bool, is_open: bool) {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        let (session, claim) = with_a_message(&dir);
        let id = session.id;
        let owner = is_open.then(|| claim.clone());
        let release = if has_failed {
            let blocker = block_log(&dir, id);
            writer.send(session, claim);
            writer.flush().await;
            std::fs::remove_dir(blocker).unwrap();
            None
        } else {
            let (_, release) = hold(&writer, &dir).await;
            writer.send(session, claim);
            Some(release)
        };
        let answer = deleted(&writer, id);
        drop(release);

        let refused = answer.await.unwrap().is_err_and(|e| e.is_busy());
        assert_eq!(refused, is_open, "{SAVE_LOST}");
        assert_eq!(StoredSession::exists(id, &dir), is_open, "{SAVE_LOST}");
        assert!(writer.flush().await.is_empty(), "{SAVE_LOST}");
        drop(owner);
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

    #[tokio::test]
    async fn a_flush_of_a_writer_that_panicked_names_what_it_owes() {
        let (_tmp, dir) = state_dir();
        let (writer, _warn_rx) = writer(&dir);
        writer.delete(MakiId::generate(), None, |_| panic!("{JOB_PANIC}"));
        writer.wake.closed().await;
        let (session, claim) = with_a_message(&dir);
        let id = session.id;
        writer.send(session, claim);

        assert_eq!(writer.flush().await, [id], "{OWED}");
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

    /// Where a session is that its file lacks.
    #[derive(Clone, Copy)]
    enum Stuck {
        InTheWrite,
        InTheQueue,
        AfterAFailure,
    }

    /// The next host of the process opens it from there.
    #[test_case(Stuck::InTheWrite ; "while_it_is_written")]
    #[test_case(Stuck::InTheQueue ; "while_another_one_is")]
    #[test_case(Stuck::AfterAFailure ; "after_a_failed_write")]
    #[tokio::test]
    async fn what_the_disk_lacks_is_handed_out(stuck: Stuck) {
        let (_tmp, dir) = state_dir();
        let (writer, mut warn_rx) = writer(&dir);
        let (session, claim) = with_a_message(&dir);
        let id = session.id;
        let (mut held, mut blocker) = (None, None);
        match stuck {
            Stuck::InTheWrite => held = Some(hold_at(&writer, session, claim).await),
            Stuck::InTheQueue => {
                held = Some(hold(&writer, &dir).await.1);
                writer.send(session, claim);
            }
            Stuck::AfterAFailure => {
                blocker = Some(block_log(&dir, id));
                writer.send(session, claim);
                next_warning(&mut warn_rx).await;
            }
        }

        let (session, claim) = writer.unsaved(id).expect(NOT_HANDED_OUT);
        assert_eq!(message_texts(&session), [msg_text(0)]);
        assert_eq!(claim.id(), id);

        drop((claim, held));
        if let Some(blocker) = blocker {
            std::fs::remove_dir(blocker).unwrap();
        }
        assert!(writer.flush().await.is_empty(), "{ALL_LANDED}");
        assert!(writer.unsaved(id).is_none(), "{NOT_HANDED_OUT}");
    }

    /// The news of a session is for its own clients. Once it ended nobody listens, and then
    /// the process has to know.
    #[test_case(true ; "of_a_live_session")]
    #[test_case(false ; "of_one_that_ended")]
    #[tokio::test]
    async fn a_session_hears_of_its_own_writes(is_live: bool) {
        let (_tmp, dir) = state_dir();
        let (writer, mut warn_rx) = writer(&dir);
        let (session, claim) = with_a_message(&dir);
        let mut own = writer.tell(session.id);
        let mut others = writer.tell(MakiId::generate());
        if !is_live {
            own.close();
        }
        let blocker = block_log(&dir, session.id);
        writer.send(session, claim);
        let heard = if is_live { &mut own } else { &mut warn_rx };
        let failed = next_warning(heard).await;
        assert!(failed.starts_with(SAVE_FAILED_PREFIX), "{failed}");

        std::fs::remove_dir(blocker).unwrap();
        writer.flush().await;
        assert_eq!(next_warning(heard).await, SAVE_RECOVERED);
        assert!(others.try_recv().is_err());
        assert!(!is_live || warn_rx.is_empty());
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

    /// What only a newer build can read is lost with the first rewrite, so the
    /// archive takes the file before that, and only once if it has all there is.
    #[test_case(false, true ; "a_summary")]
    #[test_case(false, false ; "a_rewind")]
    #[test_case(true, true ; "a_summary_after_a_new_turn")]
    #[test_case(true, false ; "a_rewind_after_a_new_turn")]
    #[tokio::test]
    async fn a_first_cut_archives_the_file_as_it_was_found(has_more: bool, is_summary: bool) {
        let (_tmp, dir) = state_dir();
        let (session, claim) = with_a_message(&dir);
        let id = session.id;
        claim.persist(&*session).unwrap();
        drop(claim);
        let log = sessions_dir(&dir).join(format!("{id}.jsonl"));
        let mut found = std::fs::read_to_string(&log).unwrap();
        found.push_str(NEWER_RECORDS);
        std::fs::write(&log, &found).unwrap();

        let (mut session, claim) = StoredSession::claim_and_load(id, &dir).unwrap();
        assert_eq!(session.messages().len(), 2);
        let (writer, _warn_rx) = writer(&dir);
        if has_more {
            session.push_message(user_message(2));
        }
        writer.send(Arc::new(session.clone()), claim.clone());
        if is_summary {
            session.replace_messages(vec![user_message(3)]);
        } else {
            session.truncate_messages(1);
        }
        writer.send(Arc::new(session), claim);
        writer.flush().await;

        assert_eq!(StoredSession::load(id, &dir).unwrap().messages().len(), 1);
        let archive = sessions_dir(&dir).join(ARCHIVE_DIR).join(id.to_string());
        let windows = StoredSession::archive_windows(id, &dir);
        assert_eq!(windows.len(), 1 + usize::from(has_more));
        let first = archive.join(format!("{}.jsonl", windows[0].seq));
        assert_eq!(std::fs::read_to_string(first).unwrap(), found);
        if has_more {
            let last = StoredSession::archive(id, windows[1].seq, &dir).unwrap();
            let last = last.expect(NOT_ARCHIVED);
            assert_eq!(message_texts(&last)[2], msg_text(2), "{NOT_ARCHIVED}");
        }
    }

    /// A disk that fails has the same to catch up on, in the same order.
    #[tokio::test]
    async fn a_failed_write_keeps_what_only_it_has() {
        let (_tmp, dir) = state_dir();
        let (writer, mut warn_rx) = writer(&dir);
        let (session, claim) = with_a_message(&dir);
        let id = session.id;
        let blocker = block_log(&dir, id);
        let mut session = StoredSession::clone(&session);
        for nth in 1..4 {
            writer.send(Arc::new(session.clone()), claim.clone());
            writer.flush().await;
            session.replace_messages(vec![user_message(nth)]);
        }
        writer.send(Arc::new(session), claim);
        next_warning(&mut warn_rx).await;
        std::fs::remove_dir(blocker).unwrap();
        drain(writer).await;

        let live = StoredSession::load(id, &dir).unwrap();
        assert_eq!(message_texts(&live), [msg_text(3)]);
        let windows = StoredSession::archive_windows(id, &dir).into_iter();
        let archived = windows.map(|window| {
            let window = StoredSession::archive(id, window.seq, &dir).unwrap();
            message_texts(&window.expect(NOT_ARCHIVED))
        });
        let expected: Vec<_> = (0..3).map(|nth| vec![msg_text(nth)]).collect();
        assert_eq!(archived.collect::<Vec<_>>(), expected, "{NOT_ARCHIVED}");
    }
}
