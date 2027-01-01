//! Session persistence with append-only JSONL log format.
//!
//! Each session is stored as `{uuid}.jsonl`, one JSON record per line. The format is
//! crash-safe: on load, any trailing run of unparseable lines is discarded (a partial
//! flush may corrupt multiple trailing records). `SessionLog` tracks cursor state to
//! enable O(delta) incremental saves. The files hold transcripts and tool output, so
//! only their owner can read them.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::iter;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::UNIX_EPOCH;

use serde_json::Value;
use tracing::{info, warn};
use uuid::Uuid;

use crate::frame::StoredFrame;
use crate::id::{MakiId, MakiIdParseError};
use crate::paths::{canonical_key, session_task_logs_dir};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::lock::{Lock, LockError};
use crate::{
    StateDir, StorageError, atomic_write, blocking, create_private_dirs, make_private, now_epoch,
    plans, private_file,
};

const SESSION_VERSION: u32 = 1;
/// 3: messages write `kind` as a bare tag with `facts` beside it, records a
/// v2 reader would skip. Bump it only when an older build would lose data
/// reading the new shape. Additive changes (new fields, new block types) need
/// no bump. The `WIRE` of `maki-acp` hashes it, so a remote client refuses a
/// host that writes messages it would drop.
pub const LOG_FORMAT_VERSION: u32 = 3;
/// v2 only nests `kind` differently, and messages still read that.
const OLDEST_LOG_FORMAT_VERSION: u32 = 2;
/// The refusal is all a user who rolled back across a format bump gets, so
/// it says which way to go and which format it found.
const NEWER_LOG_FORMAT: &str = "written by a newer maki, log format";
pub const SESSIONS_DIR: &str = "sessions";
const CWD_INDEX_FILE: &str = "cwd_latest.json";
const SCAN_CACHE_FILE: &str = "scan_cache.json";
/// Printed on stderr when a transcript never reached disk. Nobody reads a
/// `warn!` in a scripted run or a status bar that is about to close, and the
/// next `-c` would quietly continue a session missing a turn.
pub const SAVE_FAILED: &str = "maki: failed to save session ";
const DEFAULT_TITLE: &str = "New session";
pub const FORK_TITLE_PREFIX: &str = "fork of ";
const MAX_TITLE_LEN: usize = 60;
const EPOCH_CHANGED: &str = "messages were rewritten";
const FILE_CHANGED_UNDERNEATH: &str = "file changed underneath";
const FILE_REPLACED: &str = "file is gone or another took its place";
const CURSOR_AHEAD: &str = "cursor ahead of session";
const FRAME_DROPPED: &str = "frame was dropped";
const LOG_BLOATED: &str = "too many stale meta records";
const MS_PER_SECOND: u64 = 1000;
/// Every append leaves a whole meta record behind and only the last one is ever
/// read. Past this many, the log is rewritten and they all go away at once.
const MAX_APPENDS: usize = 512;
/// Where a rewrite that drops turns parks the log first, as `archive/<id>/`.
pub const ARCHIVE_DIR: &str = "archive";
/// The field of a message that names it, see [`head_changed`].
const MESSAGE_ID_FIELD: &str = "message_id";
/// Beside `<seq>.jsonl`, what sealed that window.
const ARCHIVE_META_EXT: &str = "meta";
/// Where plugins keep session-scoped data, as `data/<id>/<plugin>/`, swept on
/// delete without knowing the contents, installed plugin or not.
pub const DATA_DIR: &str = "data";
/// Where [`SessionClaim`] keeps its lock files, as `locks/<id>`. Not `<id>.lock`
/// next to the log, because [`session_entries`] reads the sessions dir on every
/// scan and would wade through one lock file per session.
const LOCKS_DIR: &str = "locks";
/// A `msg` line starts with this. Matching the prefix beats parsing the log.
const MSG_PREFIX: &[u8] = br#"{"t":"msg""#;
const META_PREFIX: &[u8] = br#"{"t":"meta""#;
/// Tool outputs older builds wrote in a shape no build reads any more. The names
/// still in use had other fields once.
const RETIRED_OUTPUTS: [&str; 6] = [
    "Diff",
    "GlobResult",
    "GrepResult",
    "MemoryRead",
    "MemoryWrite",
    "QuestionAnswers",
];
/// The two thinking modes that are neither an effort level nor a token count.
/// `Display`, `parse_setting` and the provider's thinking picker all spell
/// them from here, so every surface offers exactly the strings the parser accepts.
pub const THINKING_OFF: &str = "off";
pub const THINKING_ADAPTIVE: &str = "adaptive";

/// Hands out the token that tags one append-only run of a message list.
/// Process wide, so two runs never pick the same number.
static EPOCH: AtomicU64 = AtomicU64::new(1);

pub fn next_epoch() -> u64 {
    EPOCH.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("incompatible session version {found} (expected {expected})")]
    VersionMismatch { found: u32, expected: u32 },
    #[error(
        "session log {newer} {found}; this build reads up to {latest}",
        newer = NEWER_LOG_FORMAT,
        latest = LOG_FORMAT_VERSION
    )]
    NewerLogFormat { found: u32 },
    #[error("session ID mismatch: log owns {log_id}, got {given_id}")]
    IdMismatch { log_id: MakiId, given_id: MakiId },
    #[error("session log {path} has header id {raw_id:?} that is not a valid id: {source}")]
    CorruptHeaderId {
        path: String,
        raw_id: String,
        source: MakiIdParseError,
    },
    #[error("session log {path} has no header record")]
    MissingHeader { path: String },
    #[error("session log diverged ({reason}); rewrite required")]
    LogDiverged { reason: &'static str },
    #[error("session {id} is open in another maki process{}", owner_note(.owner))]
    Busy {
        id: MakiId,
        /// The pid the holder recorded, `None` when it recorded none (an older
        /// build, or a filesystem that refused the write).
        owner: Option<u32>,
    },
    #[error("session {given_id} cannot be written while holding the claim on {claim_id}")]
    ClaimMismatch { claim_id: MakiId, given_id: MakiId },
}

impl SessionError {
    /// "Nothing was ever written here", as opposed to "something is there and
    /// this process could not read it". A caller that creates a session when
    /// the load fails has to tell the two apart, or it answers an unreadable
    /// session by overwriting it.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Storage(StorageError::NotFound(_)))
    }

    /// Another maki owns this session. Unlike other read failures, the caller
    /// must not answer this one by starting a new session: the transcript is
    /// fine, it just belongs to someone else, and moving on quietly would hide
    /// the conflict.
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Busy { .. })
    }
}

/// The right to write one session. Every write takes one and reads the id out
/// of it, so "which session may I replace" has exactly one answer.
///
/// Take it before reading the transcript, not just before writing. Two runs
/// that both read first would still take turns clobbering each other, and the
/// second would build a whole conversation on a stale copy. That is why
/// [`Session::claim_and_load`] and [`Session::claim_latest`] do both in one go.
///
/// Clones share one lock, released when the last clone drops. That is how a
/// snapshot queued for the writer thread keeps its session locked until it
/// lands, without the process ever claiming the same id twice.
///
/// The lock is `flock(2)` on unix and `LockFileEx` on windows, through `fs4`.
/// Both belong to the open file, not the process, so claiming twice in one
/// process conflicts just like two processes do. That is why holders clone
/// instead of claiming again, and why the tests need no second process. With
/// per-process `fcntl` locks those tests would pass without proving anything.
#[derive(Clone)]
pub struct SessionClaim(Arc<ClaimInner>);

struct ClaimInner {
    id: MakiId,
    /// Lets [`Drop`] check whether the id ever got a transcript.
    dir: PathBuf,
    /// `None` where the filesystem cannot lock (some NFS, 9p, a read-only state
    /// dir). Refusing to run there would break setups that work today, so the
    /// claim still gates every write but protects nothing.
    lock: Option<Lock>,
    origin: ClaimOrigin,
    /// Where [`SessionClaim::persist`] appends next. It lives on the claim
    /// because a cursor is only safe while nobody else can write the file. Kept
    /// past its claim, it could append to a file another process replaced.
    cursor: Mutex<Option<SessionLog>>,
    /// It outlives a cursor, and a load knows it too. `None` for a file only its
    /// content can tell of.
    saved: Mutex<Option<Saved>>,
}

/// What the file of a session holds.
#[derive(Clone, Copy)]
struct Saved {
    /// [`Session::drops`] of it.
    drops: u64,
    /// [`Session::sizes`] of it as loaded, until this process writes the file.
    loaded: Option<[usize; 4]>,
    /// It has records only a newer build can read, see [`load_jsonl`].
    has_unread: bool,
}

/// Every write goes to [`jsonl_path`], so only an id an older maki wrote can
/// have a legacy-named transcript. A minted id never has one, and its last
/// claim can skip scanning the sessions dir for it.
enum ClaimOrigin {
    Fresh,
    Existing,
}

impl fmt::Debug for SessionClaim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionClaim")
            .field("id", &self.0.id)
            .field("locked", &self.0.lock.is_some())
            .finish()
    }
}

impl SessionClaim {
    fn new(id: MakiId, dir: PathBuf, lock: Option<Lock>, origin: ClaimOrigin) -> Self {
        Self(Arc::new(ClaimInner {
            id,
            dir,
            lock,
            origin,
            cursor: Mutex::default(),
            saved: Mutex::default(),
        }))
    }

    pub fn acquire(id: MakiId, dir: &StateDir) -> Result<Self, SessionError> {
        Self::acquire_in(id, &dir.ensure_subdir(SESSIONS_DIR)?)
    }

    /// Retries for a moment before calling the session busy. Claims are dropped
    /// and retaken all the time (a tab swaps sessions, a delete retakes what a
    /// closed tab let go), and a tool or MCP server caught between fork and
    /// exec still holds a copy of the fd we just closed. A real holder outlasts
    /// the retry, see [`Lock::acquire_retrying`].
    pub fn acquire_in(id: MakiId, dir: &Path) -> Result<Self, SessionError> {
        Self::from_lock(
            id,
            dir,
            Lock::acquire_retrying(&claimable(dir, id)),
            ClaimOrigin::Existing,
        )
    }

    /// [`Self::acquire`] with the retry on the tokio timer instead of a
    /// sleeping thread.
    pub async fn acquire_async(id: MakiId, dir: &StateDir) -> Result<Self, SessionError> {
        let sessions_dir = dir.path().join(SESSIONS_DIR);
        let dir = sessions_dir.clone();
        let path = blocking(move || create_private_dirs(&dir).map(|()| claimable(&dir, id)))
            .await
            .map_err(StorageError::from)?;
        let lock = Lock::acquire_retrying_async(path).await;
        Self::from_lock(id, &sessions_dir, lock, ClaimOrigin::Existing)
    }

    fn from_lock(
        id: MakiId,
        dir: &Path,
        lock: Result<Lock, LockError>,
        origin: ClaimOrigin,
    ) -> Result<Self, SessionError> {
        match lock {
            Ok(lock) => {
                record_owner(&lock_path(dir, id));
                Ok(Self::new(id, dir.to_path_buf(), Some(lock), origin))
            }
            Err(LockError::Held { .. }) => Err(SessionError::Busy {
                id,
                owner: read_owner(&lock_path(dir, id)),
            }),
            Err(LockError::Io { path, source }) => {
                warn!(
                    error = %source,
                    path = %path.display(),
                    session_id = %id,
                    "cannot lock session; concurrent writes to it are unprotected"
                );
                Ok(Self::new(id, dir.to_path_buf(), None, origin))
            }
        }
    }

    /// A claim on a newly minted id. Nobody else can hold an id nobody has seen,
    /// so this never fails.
    pub fn fresh(dir: &StateDir) -> Self {
        let id = MakiId::generate();
        let sessions_dir = dir.path().join(SESSIONS_DIR);
        let lock = Lock::acquire(&claimable(&sessions_dir, id));
        Self::from_lock(id, &sessions_dir, lock, ClaimOrigin::Fresh).unwrap_or_else(|e| {
            warn!(error = %e, session_id = %id, "fresh session left unprotected");
            Self::new(id, sessions_dir, None, ClaimOrigin::Fresh)
        })
    }

    /// Whether a writer holds `id` right now. Unlike [`Self::acquire`] it
    /// never waits and never takes the claim, so a reader asking is never
    /// slowed down and never gets in a writer's way.
    pub fn is_held(id: MakiId, dir: &StateDir) -> bool {
        let path = claimable(&dir.path().join(SESSIONS_DIR), id);
        matches!(Lock::acquire_shared(&path), Err(LockError::Held { .. }))
    }

    pub fn id(&self) -> MakiId {
        self.0.id
    }

    /// Whether anyone but the caller holds the claim too.
    pub fn is_shared(&self) -> bool {
        Arc::strong_count(&self.0) > 1
    }

    /// Writes `session` the cheapest sound way: an append while the cursor this
    /// claim keeps still describes the file, a full rewrite otherwise.
    pub fn persist<M, U, T>(&self, session: &Session<M, U, T>) -> Result<(), SessionError>
    where
        M: LoggedMessage + Serialize + DeserializeOwned,
        U: Serialize,
        T: Serialize,
    {
        self.persist_over(session, false)
    }

    /// [`Self::persist`] for a session that is about to lose turns, whose file the
    /// archive then gets. One this process only loaded can hold what it cannot
    /// read, and a rewrite would lose that. So it stays as it is for the archive,
    /// or goes there first when `session` has more.
    pub fn persist_before_cut<M, U, T>(
        &self,
        session: &Session<M, U, T>,
    ) -> Result<(), SessionError>
    where
        M: LoggedMessage + Serialize + DeserializeOwned,
        U: Serialize,
        T: Serialize,
    {
        let saved = self.saved().filter(|saved| saved.drops == session.drops);
        let loaded = saved.and_then(|saved| saved.loaded);
        let has_more = |loaded| iter::zip(session.sizes(), loaded).any(|(now, then)| now > then);
        if loaded.is_some_and(|loaded| !has_more(loaded)) {
            return Ok(());
        }
        self.persist_over(session, loaded.is_some())
    }

    /// `is_kept` parks a file that has to be written anew, whatever it holds.
    fn persist_over<M, U, T>(
        &self,
        session: &Session<M, U, T>,
        is_kept: bool,
    ) -> Result<(), SessionError>
    where
        M: LoggedMessage + Serialize + DeserializeOwned,
        U: Serialize,
        T: Serialize,
    {
        self.allows(session.id)?;
        let mut cursor = self.0.cursor.lock().unwrap_or_else(PoisonError::into_inner);
        let mut diverged = None;
        if let Some(log) = cursor.as_mut() {
            // Without a lock another process can delete the session while this
            // one has it open, and what was deleted must not come back.
            if self.0.lock.is_none() && !log.path.exists() {
                return Err(StorageError::NotFound(self.0.id.to_string()).into());
            }
            // A failed append rolls the file back to the last full record, so
            // the cursor still fits. Keeping it saves a second full write, the
            // last thing a failing disk needs.
            match log.append(self, session) {
                Err(SessionError::LogDiverged { reason }) => diverged = Some(reason),
                appended => return appended,
            }
        }
        let is_kept = is_kept || cursor.as_ref().is_some_and(SessionLog::is_replaced);
        let written = SessionLog::write_canonical(&self.0.dir, self, session, is_kept);
        let log = match (written, cursor.as_mut()) {
            (Ok(log), _) => log,
            // A full disk can still have room for an append. The next rewrite
            // is tried as many appends later.
            (Err(_), Some(log)) if diverged == Some(LOG_BLOATED) => {
                log.appends = 0;
                return log.append(self, session);
            }
            // The old cursor stays, since it tells our file from another's.
            (Err(e), _) => return Err(e),
        };
        // It is void now, whatever becomes of the index.
        *cursor = None;
        update_cwd_index(&self.0.dir, &session.cwd, session.id)?;
        *cursor = Some(log);
        Ok(())
    }

    /// Makes the session of this claim the one its folder goes on with, as writing it
    /// would. For one a user opens, who may only look at it.
    pub fn note_opened(&self, cwd: &str) -> Result<(), StorageError> {
        update_cwd_index(&self.0.dir, cwd, self.0.id)
    }

    /// For writes that bypass [`Self::persist`], which leave the cursor
    /// pointing at a file that is gone.
    fn forget_cursor(&self) {
        *self.0.cursor.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn saved(&self) -> Option<Saved> {
        let saved = *self.lock_saved();
        saved.filter(|_| jsonl_path(&self.0.dir, self.0.id).exists())
    }

    fn lock_saved(&self) -> MutexGuard<'_, Option<Saved>> {
        let saved = &self.0.saved;
        saved.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The one check between a claim and a write.
    fn allows(&self, id: MakiId) -> Result<(), SessionError> {
        match self.0.id == id {
            true => Ok(()),
            false => Err(SessionError::ClaimMismatch {
                claim_id: self.0.id,
                given_id: id,
            }),
        }
    }
}

impl Drop for ClaimInner {
    /// Every run claims an id before it knows if a turn will happen, so a maki
    /// opened and quit leaves a lock file for an id with no session, and so
    /// does a delete. The last holder is the only one who knows nothing will
    /// write the id again, so it removes the file. Otherwise `locks/` grows by
    /// one file per session ever created.
    ///
    /// The flock is still held here, since fields drop after this body, so a
    /// process that opened the file before the unlink has to wait for us. It
    /// then locks a file nobody else can find. That is harmless, because only
    /// ids without a transcript get here and there is nothing to clobber.
    fn drop(&mut self) {
        if self.lock.is_none() {
            return;
        }
        let path = lock_path(&self.dir, self.id);
        if self.has_transcript() {
            // The next holder records itself, and an older build never does,
            // so a pid left here would name a process that let go.
            let _ = fs::write(path, "");
        } else {
            let _ = fs::remove_file(path);
        }
    }
}

impl ClaimInner {
    fn has_transcript(&self) -> bool {
        match self.origin {
            ClaimOrigin::Fresh => jsonl_path(&self.dir, self.id).exists(),
            ClaimOrigin::Existing => locate_session_file(&self.dir, self.id).is_some(),
        }
    }
}

fn locks_dir(dir: &Path) -> PathBuf {
    dir.join(LOCKS_DIR)
}

fn lock_path(dir: &Path, id: MakiId) -> PathBuf {
    locks_dir(dir).join(id.to_string())
}

/// [`lock_path`] for whoever takes the lock. A claim is often the first to need
/// the sessions dir, so it makes it, for the owner alone. If that fails, taking
/// the lock says why.
fn claimable(dir: &Path, id: MakiId) -> PathBuf {
    let _ = create_private_dirs(&locks_dir(dir));
    lock_path(dir, id)
}

/// One live owner per session: whoever holds the claim writes its pid into
/// the lock file, so `-r` and `delete` can name the process in the way. The
/// flock is advisory, so the write goes through while it is held. A failed
/// write (Windows locks the bytes) only costs the name.
fn record_owner(path: &Path) {
    let _ = fs::write(path, process::id().to_string());
}

fn read_owner(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn owner_note(owner: &Option<u32>) -> String {
    owner.map_or_else(String::new, |pid| format!(" (pid {pid})"))
}

/// Per-model token breakdown entry. Mirrors the four usage counters tracked by
/// the active provider; kept storage-local to avoid a circular dependency on
/// `maki-providers`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StoredTokenUsage {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub cache_creation: u64,
    #[serde(default)]
    pub cache_read: u64,
    /// What the turns billed, in USD. Prices move (some providers by the hour),
    /// so re-pricing these counters later would be fiction. `None` on unpriced
    /// models, and on entries written before we recorded it until the next load
    /// settles an estimate into them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    /// What the same turn would have billed at the provider's published list
    /// price, kept only for subsidised (flat-subscription) models. `None`
    /// on every ordinary turn, and on entries written before this field
    /// existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subsidised_list_cost: Option<f64>,
}

impl StoredTokenUsage {
    pub fn total_input(&self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_creation)
    }

    pub fn total(&self) -> u64 {
        self.total_input().saturating_add(self.output)
    }
}

impl std::ops::AddAssign for StoredTokenUsage {
    fn add_assign(&mut self, rhs: Self) {
        self.input = self.input.saturating_add(rhs.input);
        self.output = self.output.saturating_add(rhs.output);
        self.cache_creation = self.cache_creation.saturating_add(rhs.cache_creation);
        self.cache_read = self.cache_read.saturating_add(rhs.cache_read);
        add_cost(&mut self.cost, rhs.cost);
        add_cost(&mut self.subsidised_list_cost, rhs.subsidised_list_cost);
    }
}

/// The one way costs are summed, re-exported by `maki-providers` so every
/// running total agrees: `None` until the first priced turn shows up, and from
/// there it only grows.
pub fn add_cost(total: &mut Option<f64>, addend: Option<f64>) {
    if let Some(addend) = addend {
        *total = Some(total.unwrap_or_default() + addend);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    #[serde(default)]
    pub mode: Option<StoredMode>,
    #[serde(default)]
    pub plan_path: Option<String>,
    /// The plan was shown for review. Older builds set it on the first write,
    /// and the name stays so their session files still load.
    #[serde(default)]
    pub plan_written: bool,
    #[serde(default)]
    pub session_rules: Vec<StoredRule>,
    #[serde(default)]
    pub context_size: u32,
    /// Per-session override of the model's own context window, in tokens.
    /// `None` means the catalog value for the spec applies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_draft: Option<String>,
    /// The plugins that changed `input_draft`, `None` when none did. Enter
    /// weighs them before it runs the draft as a command or a shell line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_draft_writers: Option<StoredWriters>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued_messages: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<StoredThinking>,
    /// The user chose `thinking` for this session, so a `provider.models` entry
    /// for a model they switch to must not put its own level over it. A level
    /// the config seeded carries false, which is what lets a switch follow the
    /// entry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub thinking_explicit: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub workflow: bool,
    /// `None` when the user never set yolo for this session, which is what
    /// makes `--yolo` a property of the invocation rather than of the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yolo: Option<bool>,
    /// Background tasks the model holds a receipt for and has not read the
    /// result of. Whatever is left here on resume died with the process that
    /// ran it, and the model is told so instead of waiting forever.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_background: Vec<String>,
    /// The calls whose tasks the user deleted. Their transcript still says that they
    /// moved to the background, and would bring the tasks back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forgotten_tasks: Vec<String>,
}

/// Messages plus the token of the run they belong to. Comparing tokens tells
/// an append from a rewrite, with no need to diff the lists.
#[derive(Clone)]
pub struct HistorySnapshot<M> {
    pub epoch: u64,
    pub messages: Arc<Vec<M>>,
    /// The prefix the messages were sent under. They are only valid together,
    /// so every owner of a transcript saves both.
    pub frame: Option<Arc<StoredFrame>>,
    /// In memory only: a resumed process rebuilds it from `frame`.
    pub tools: Option<SessionTools>,
    /// What the user typed for the first message, when a layer's rewrite of
    /// it still holds it whole. The default title names the session after
    /// this instead of the context a layer wrapped around it. In memory only:
    /// the title it produced is what gets saved.
    pub title_source: Option<Arc<str>>,
}

/// The `tools` array the messages went out with, so a reader sending its own
/// request on top of them lands on the same cache prefix. Only on the model it
/// was fitted for: another has no cache to hit, and may 400 on deferred entries.
#[derive(Clone)]
pub struct SessionTools {
    pub model: String,
    pub wire: Arc<Value>,
}

impl<M> HistorySnapshot<M> {
    pub fn new(messages: Vec<M>) -> Self {
        Self {
            epoch: next_epoch(),
            messages: Arc::new(messages),
            frame: None,
            tools: None,
            title_source: None,
        }
    }
}

impl<M> Default for HistorySnapshot<M> {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

/// The conversation collections are private so every change goes through a
/// mutator that classifies itself: `revision` says "this needs writing",
/// `epoch` says "append cursors into the log are void". The other fields stay
/// public because the meta record is rewritten in full on every append, so
/// they hold no cursor to spoil. `cwd` and `model` are the exception: they
/// live in the header record, which only a rewrite touches, so changes must
/// go through their setters.
///
/// [`SessionMeta`] is the part the owner mirrors from its own live state and
/// hands over whole on every checkpoint. Whatever the session maintains itself
/// gets a field of its own instead, so a checkpoint never copies it out and
/// back in only to compare it against itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session<M, U, T> {
    pub version: u32,
    pub id: MakiId,
    pub title: String,
    pub cwd: String,
    pub model: String,
    messages: Arc<Vec<M>>,
    pub token_usage: U,
    #[serde(default = "HashMap::new")]
    tool_outputs: HashMap<String, Arc<T>>,
    #[serde(default = "HashMap::new", skip_serializing_if = "HashMap::is_empty")]
    subagent_messages: HashMap<String, Arc<Vec<M>>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    subagents: Vec<StoredSubagent>,
    /// Per-model usage, keyed by the model `provider/id` spec so one id served
    /// by two providers stays two rows. Sessions written before spec keys kept
    /// bare ids in the meta record's `usage_by_model`; those rows are re-keyed
    /// when the session loads, so one key format is all anything ever reads.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    usage_by_spec: HashMap<String, StoredTokenUsage>,
    #[serde(flatten)]
    pub meta: SessionMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    frame: Option<Arc<StoredFrame>>,
    pub created_at: u64,
    pub updated_at: u64,
    /// Bumped by every mutation, so a checkpoint knows if there is anything
    /// to write.
    #[serde(skip)]
    revision: u64,
    /// Bumped by every mutation except `meta`, so a checkpoint can tell a tool
    /// result, which has to reach disk now, from a keystroke in the draft,
    /// which can wait for the keystrokes behind it.
    #[serde(skip)]
    content_revision: u64,
    /// The append-only run `messages` belongs to, adopted from the producer's
    /// snapshot or minted fresh when this session rewrites them itself. Once
    /// it changes, every append cursor into the log is void.
    #[serde(skip, default = "next_epoch")]
    epoch: u64,
    /// Bumped when this session rewrites a collection in place (replaced
    /// messages, tool outputs or subagent histories). Kept apart from
    /// `epoch` so `set_history` adopting a producer's snapshot can never
    /// erase a locally minted void: cursor validity is the pair.
    #[serde(skip)]
    rewrites: u64,
    /// Why the next rewrite that drops turns would park the log. Set by the
    /// mutator that dropped messages, read when the archive is written, and
    /// never serialized: a loaded session has dropped nothing.
    #[serde(skip)]
    sealed_by: SealedBy,
    /// Bumped by every mutation that takes turns away, or state that hung off
    /// them. A log last written at another count still has some of that.
    #[serde(skip)]
    drops: u64,
}

#[derive(Serialize)]
pub struct SessionSummary {
    pub id: MakiId,
    pub title: String,
    pub cwd: String,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoredEffect {
    Allow,
    Deny,
}

/// What the plugins that wrote a draft held, kept only as far as a reload
/// can vouch for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoredWriters {
    /// Each of them could send a prompt, which takes `agent` and
    /// `session_write`, like the sender of a turn a rewind or a fork brought
    /// back.
    Agent,
    /// Their grants were lost, so they hold nothing. A value from a newer
    /// maki lands here too, so it costs the draft its writers and not the
    /// whole meta line.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoredMode {
    Build,
    Plan,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredRule {
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub effect: StoredEffect,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ThinkingParseError {
    #[error(
        "unknown thinking value {0:?} (use off, adaptive, minimal, low, medium, high, xhigh, max, or a token budget)"
    )]
    Unknown(String),
    #[error("thinking budget must be greater than zero")]
    BudgetZero,
}

/// Floor for every token budget sent to a provider; some APIs reject smaller values.
pub const MIN_THINKING_BUDGET: u32 = 1024;

/// Thinking effort level. Declaration order is intensity order: the `Ord`
/// derive and [`Effort::ALL`] rely on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl Effort {
    pub const ALL: [Self; 6] = [
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Percentage of the model's max thinking budget this level spends.
    pub const fn percent(self) -> u32 {
        match self {
            Self::Minimal => 10,
            Self::Low => 20,
            Self::Medium => 40,
            Self::High => 60,
            Self::XHigh => 80,
            Self::Max => 100,
        }
    }

    /// `percent` of `max`, clamped to `[MIN_THINKING_BUDGET, max]`.
    /// A `max` below the floor is raised to it.
    pub fn budget(self, max: u32) -> u32 {
        let max = max.max(MIN_THINKING_BUDGET);
        let tokens = (u64::from(max) * u64::from(self.percent()) / 100) as u32;
        tokens.clamp(MIN_THINKING_BUDGET, max)
    }

    /// Inverse of [`Self::budget`]: the lowest level whose percentage covers
    /// `n` tokens out of `max`. Budgets at or above `max` map to `Max`.
    pub fn from_budget(n: u32, max: u32) -> Self {
        let pct = u64::from(n).saturating_mul(100) / u64::from(max.max(1));
        Self::ALL
            .into_iter()
            .find(|e| u64::from(e.percent()) >= pct)
            .unwrap_or(Self::Max)
    }

    /// Nearest level a provider accepts: exact match keeps `self`, otherwise
    /// the closest lower supported level, otherwise the lowest supported.
    /// An empty `supported` list returns `self` unchanged (dynamic model
    /// listings may not declare supported efforts).
    pub fn snap(self, supported: &[Self]) -> Self {
        if supported.is_empty() || supported.contains(&self) {
            return self;
        }
        supported
            .iter()
            .rev()
            .find(|&&e| e < self)
            .copied()
            .unwrap_or(supported[0])
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Effort {
    type Err = ThinkingParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|e| e.as_str() == s)
            .ok_or_else(|| ThinkingParseError::Unknown(s.to_string()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", tag = "kind")]
pub enum StoredThinking {
    Off,
    Adaptive,
    Effort { level: Effort },
    Budget { tokens: u32 },
}

impl StoredThinking {
    /// The one string-to-thinking parser: `/thinking`, `always_thinking`
    /// config, and the Lua agent API all delegate here.
    pub fn parse_setting(input: &str) -> Result<Self, ThinkingParseError> {
        match input.trim() {
            THINKING_OFF => Ok(Self::Off),
            THINKING_ADAPTIVE => Ok(Self::Adaptive),
            other => {
                if let Ok(level) = other.parse::<Effort>() {
                    return Ok(Self::Effort { level });
                }
                match other.parse::<u32>() {
                    Ok(0) => Err(ThinkingParseError::BudgetZero),
                    Ok(n) => Ok(Self::Budget { tokens: n }),
                    Err(_) => Err(ThinkingParseError::Unknown(other.to_string())),
                }
            }
        }
    }
}

/// Inverse of [`StoredThinking::parse_setting`].
impl fmt::Display for StoredThinking {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Off => f.write_str(THINKING_OFF),
            Self::Adaptive => f.write_str(THINKING_ADAPTIVE),
            Self::Effort { level } => f.write_str(level.as_str()),
            Self::Budget { tokens } => write!(f, "{tokens}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredSubagent {
    pub tool_use_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Absent on subagents written before this was recorded, and the one flag
    /// that says whether `fast` below is the subagent's or just a default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<StoredThinking>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast: bool,
    /// The plugin that opened it, absent on a task a tool call spawned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<Arc<str>>,
    /// The call it ran under when that is not its own, like a `batch`. No
    /// message names such a task, so only this ties it to the chat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    /// Unix seconds. Absent on subagents written before they were recorded,
    /// and `ended_at` on one killed mid-run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    /// Why it failed. A task without one may still have failed, if it was
    /// written before this was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What the log reads out of a message it otherwise only stores.
pub trait TitleSource {
    fn first_user_text(&self) -> Option<&str>;

    /// The calls it holds a background receipt for, see
    /// [`SessionMeta::pending_background`].
    fn receipts(&self) -> &[String] {
        &[]
    }

    /// The call whose receipt it settles.
    fn settled_call(&self) -> Option<&str> {
        None
    }
}

/// Whether `history` answers its last receipt for the call `id`. Older sessions
/// can hold an id twice.
pub fn is_answered<M: TitleSource>(history: &[M], id: &str) -> bool {
    let answers = |message: &M| message.settled_call() == Some(id);
    history
        .iter()
        .rev()
        .find(|message| answers(message) || message.receipts().iter().any(|receipt| receipt == id))
        .is_some_and(answers)
}

/// What tells a new compaction from an edit of the old transcript.
pub trait LoggedMessage {
    /// Whether it is the last message a compaction wrote.
    fn ends_compaction_head(&self) -> bool;
    /// The part of it no later edit takes out.
    fn without_thinking(&self) -> Self;
}

/// A pasted code block bakes `\n` into a title and skews width-based padding
/// in single-line UI like the picker, so every title entry point calls this.
/// Titles reach terminals as they are (`maki session list`), and an imported
/// one may hold anything, so control characters split words too. An ESC or
/// BEL left in could write the clipboard (OSC 52) or fake a link. Marks nobody
/// sees go as well, as [`visible`] says.
pub fn normalize_title(title: &str) -> String {
    title
        .split(|c: char| c.is_whitespace() || c.is_control())
        .map(visible)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `word` without the marks that would reorder the row it is drawn in, or that
/// show nothing where they stand. A joiner stays between two characters and a
/// selector behind one, since emoji and some scripts are spelled with them.
fn visible(word: &str) -> String {
    let mut chars = word.chars().filter(|c| !is_hidden_mark(*c)).peekable();
    let mut kept = String::with_capacity(word.len());
    while let Some(c) = chars.next() {
        let is_kept = match c {
            c if is_joiner(c) => {
                let next = chars.peek();
                !kept.is_empty()
                    && next.is_some_and(|next| !is_joiner(*next) && !is_selector(*next))
            }
            c if is_selector(c) => !kept.is_empty(),
            _ => true,
        };
        if is_kept {
            kept.push(c);
        }
    }
    kept
}

/// What sets the direction of the text around it, and what has no width and no
/// say in how its neighbors look.
fn is_hidden_mark(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{61c}'
            | '\u{180e}'
            | '\u{200b}'
            | '\u{200e}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
    )
}

fn is_joiner(c: char) -> bool {
    matches!(c, '\u{200c}' | '\u{200d}')
}

/// Picks how the character before it is drawn. The tags are what the flags of
/// England, Scotland and Wales are spelled with.
fn is_selector(c: char) -> bool {
    matches!(
        c,
        '\u{34f}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0001}'..='\u{e007f}' | '\u{e0100}'..='\u{e01ef}'
    )
}

pub fn generate_title<M: TitleSource>(messages: &[M]) -> String {
    title_from(messages.iter().find_map(|m| m.first_user_text()))
}

/// The title a session called `title` takes from its messages, `None` for one
/// that has a title of its own. `typed` stands in for the first message's text,
/// which may hold a layer's rewrite of what the user typed.
pub fn derived_title<M: TitleSource>(
    title: &str,
    typed: Option<&str>,
    messages: &[M],
) -> Option<String> {
    (title == DEFAULT_TITLE)
        .then(|| title_from(typed.or_else(|| messages.iter().find_map(|m| m.first_user_text()))))
}

fn title_from(text: Option<&str>) -> String {
    let text = text.map(normalize_title).unwrap_or_default();
    if text.is_empty() {
        return DEFAULT_TITLE.into();
    }
    if text.len() <= MAX_TITLE_LEN {
        return text;
    }

    let boundary = text.floor_char_boundary(MAX_TITLE_LEN);
    let truncated = &text[..boundary];
    match truncated.rfind(' ') {
        Some(pos) if pos > MAX_TITLE_LEN / 2 => format!("{}…", &truncated[..pos]),
        _ => format!("{truncated}…"),
    }
}

// -- JSONL record types --

// `Meta` is the log's full-metadata record; boxing it would fight the
// `#[serde(flatten)]` on `meta` and buys nothing on a deserialize-only type.
#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize)]
#[serde(tag = "t")]
enum LogRecord<M, U, T> {
    #[serde(rename = "header")]
    Header {
        v: u32,
        id: MakiId,
        model: String,
        cwd: String,
        created_at: u64,
    },
    #[serde(rename = "msg")]
    Msg { d: M },
    #[serde(rename = "out")]
    Out { id: String, d: T },
    #[serde(rename = "sub_msg")]
    SubMsg { sub: String, d: M },
    /// Written only when the frame changes. The last one wins on load.
    #[serde(rename = "frame")]
    Frame { d: Arc<StoredFrame> },
    #[serde(rename = "meta")]
    Meta {
        title: String,
        token_usage: U,
        updated_at: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        subagents: Vec<StoredSubagent>,
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        usage_by_spec: HashMap<String, StoredTokenUsage>,
        #[serde(default, skip_serializing)]
        usage_by_model: HashMap<String, StoredTokenUsage>,
        #[serde(flatten)]
        meta: SessionMeta,
    },
}

// -- SessionLog: append-only persistence --

pub struct SessionLog {
    session_id: MakiId,
    path: PathBuf,
    file: File,
    /// The session's `(epoch, rewrites)` at the last write. Appending is
    /// sound only while both stay the same.
    saved_epoch: u64,
    saved_rewrites: u64,
    /// Length of the file after the last write. Anything else means someone
    /// truncated, deleted or wrote it, and an append would corrupt it.
    saved_len: u64,
    saved_msg_count: usize,
    appends: usize,
    saved_tool_ids: HashSet<String>,
    saved_sub_msg_counts: HashMap<String, usize>,
    /// Serialized trailing meta record; lets `append` persist meta-only
    /// changes (title, draft, updated_at) instead of dropping them.
    saved_meta: Vec<u8>,
    saved_frame: Option<Arc<StoredFrame>>,
}

fn sub_msg_snapshot<M>(map: &HashMap<String, Arc<Vec<M>>>) -> HashMap<String, usize> {
    map.iter().map(|(k, v)| (k.clone(), v.len())).collect()
}

/// Compaction and rewind hand the log a message list without some turns it
/// holds, and writing that out would lose them. So the old file first gets a
/// second name under `archive/<id>/`, where it stays until the session is
/// deleted: the turns compaction drops are history too. Its own path is
/// untouched until the rename, so [`SessionLog::rewrite`] keeps its
/// crash-safety promise.
///
/// So does one with records only a newer build can read, since no rewrite has
/// them. One that `is_kept` is parked whatever it holds: another process wrote
/// it, or this one has not yet, see [`SessionClaim::persist_before_cut`].
fn archive_if_dropping<M, U, T>(
    dir: &Path,
    claim: &SessionClaim,
    session: &Session<M, U, T>,
    is_kept: bool,
) where
    M: LoggedMessage + Serialize + DeserializeOwned,
{
    let path = jsonl_path(dir, session.id);
    let is_loss = claim
        .saved()
        .is_some_and(|saved| saved.has_unread || saved.drops != session.drops);
    let sealed_by = if is_kept {
        SealedBy::Unknown
    } else if is_loss || log_holds_dropped_messages(&path, &session.messages) {
        session.sealed_by
    } else {
        return;
    };

    let archive_dir = dir.join(ARCHIVE_DIR).join(session.id.to_string());
    if let Err(e) = create_private_dirs(&archive_dir) {
        warn!(error = %e, session_id = %session.id, "cannot create session archive dir");
        return;
    }
    let next = next_archive_seq(&archive_dir);
    let archive_path = archive_dir.join(format!("{next}.jsonl"));
    if let Err(e) = link_archive(&path, &archive_path) {
        warn!(
            error = %e,
            session_id = %session.id,
            "cannot archive session log before dropping rewrite"
        );
        return;
    }
    // The live log is about to be renamed away. If the archive's directory
    // entry is not durable by then, a crash frees the only inode holding the
    // dropped turns, which is the loss this whole function exists to prevent.
    crate::sync_parent_dir(&archive_path);
    write_archive_meta(&archive_path, sealed_by, session.updated_at);
    info!(
        session_id = %session.id,
        new_msgs = session.messages.len(),
        sealed_by = sealed_by.as_str(),
        archive = %archive_path.display(),
        "archived session log before dropping rewrite"
    );
}

/// Whether `next` lacks messages `prev` holds: it is shorter, or its head
/// changed, which is where compaction puts its summary. The summary plus the
/// kept tail can be as long as the turns it replaced, so the count alone
/// misses it. Edits further in, like thinking unbound by a new frame, drop
/// nothing.
///
/// What it answers yes to loses the state no turn reaches any more, so it must
/// say what [`log_holds_dropped_messages`] says of the log, or that state goes
/// unarchived.
fn drops_messages<M: LoggedMessage + PartialEq + Serialize>(prev: &[M], next: &[M]) -> bool {
    next.len() < prev.len() || !has_same_head(prev, next)
}

/// Whether both start with what the same compaction wrote, or without one with
/// the same message. A compaction always writes a new head, and a cut never does.
pub fn has_same_head<M: LoggedMessage + PartialEq + Serialize>(prev: &[M], next: &[M]) -> bool {
    let mut heads = prev.iter().zip(next).take(head_len(next));
    heads.all(|(prev, next)| prev == next || is_same_message(prev, next))
}

/// How many messages up front say which compaction wrote them. All of its head,
/// because two over the same kept tail open with the same question and stamp,
/// and without ids they differ only in the summary behind it. Without a
/// compaction the first message is enough.
fn head_len<M: LoggedMessage>(messages: &[M]) -> usize {
    messages
        .iter()
        .position(M::ends_compaction_head)
        .map_or(1, |last| last + 1)
}

/// The message half of a [`LogRecord::Msg`] line, so reading one needs no
/// `U` or `T`.
#[derive(Deserialize)]
struct MsgLine<M> {
    d: M,
}

/// [`drops_messages`] with the log on disk as `prev`, which matters when
/// writes were coalesced or the file came from another run. A longer log stops
/// the scan at the first line past `next`. A growing one still walks to EOF
/// once per rewrite, so it reads into one reused byte buffer instead of a
/// `String` per line, which used to show up next to the write itself. A
/// missing or unreadable file answers no: nobody should lose a save because
/// the old file would not read.
fn log_holds_dropped_messages<M>(path: &Path, next: &[M]) -> bool
where
    M: LoggedMessage + Serialize + DeserializeOwned,
{
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let head_len = head_len(next);
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut count = 0;
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return false,
            Ok(_) => {}
        }
        // A torn last line is no message.
        if !line.starts_with(MSG_PREFIX) || !line.ends_with(b"\n") {
            continue;
        }
        count += 1;
        if count > next.len() || (count <= head_len && message_changed(&line, &next[count - 1])) {
            return true;
        }
    }
}

/// Every headless process starts with a rewrite, so a wrong yes here would
/// copy the whole log into the archive on each run. That is why the old message
/// is read and written again the way this build writes it: one an older build
/// wrote in another shape is still the same message. One this build cannot
/// read gives no verdict and leaves it to the count.
fn message_changed<M>(line: &[u8], next: &M) -> bool
where
    M: LoggedMessage + Serialize + DeserializeOwned,
{
    let Ok(MsgLine { d: prev }) = serde_json::from_slice::<MsgLine<M>>(line) else {
        return false;
    };
    !is_same_message(&prev, next)
}

/// The host takes thinking out of old messages in place, which drops no turn.
///
/// Two ids tell two messages apart that say the same, as the questions of two
/// compactions can. A missing one says nothing: a message stored before ids
/// were kept is named when its session opens.
fn is_same_message<M: LoggedMessage + Serialize>(prev: &M, next: &M) -> bool {
    let [(prev_id, prev), (next_id, next)] =
        [prev, next].map(|message| split_message_id(&message.without_thinking()));
    prev == next && (prev_id.is_none() || next_id.is_none() || prev_id == next_id)
}

fn split_message_id<M: Serialize>(message: &M) -> (Option<Value>, Option<Value>) {
    let mut value = serde_json::to_value(message).ok();
    let fields = value.as_mut().and_then(Value::as_object_mut);
    let id = fields.and_then(|fields| fields.remove(MESSAGE_ID_FIELD));
    (id, value)
}

/// The archive is a second name for the log's current inode. The rewrite
/// renames a fresh file over the path, so the old bytes stay whole under the
/// new name and not one of them is copied. Filesystems with no links (FAT32 on
/// a stick) fall back to a plain copy.
fn link_archive(from: &Path, to: &Path) -> Result<(), std::io::Error> {
    if fs::hard_link(from, to).is_err() {
        // `create_new` first: the name is only free if the seq scan saw every
        // archive, and `fs::copy` would truncate the one it collided with.
        OpenOptions::new().write(true).create_new(true).open(to)?;
        fs::copy(from, to).inspect_err(|_| {
            let _ = fs::remove_file(to);
        })?;
    }
    // Both ways keep the mode an older build gave the log.
    make_private(to);
    Ok(())
}

/// The next `<seq>.jsonl`, counting up from the newest name already there. A
/// number cannot step back the way a clock does after an NTP fix or a suspend,
/// so the order is always the truth. The mtime says when.
fn next_archive_seq(archive_dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(archive_dir) else {
        return 1;
    };
    let newest = entries.flatten().filter_map(|entry| {
        let path = entry.path();
        if !is_jsonl(&path) {
            return None;
        }
        path.file_stem()?.to_str()?.parse::<u64>().ok()
    });
    newest.max().map_or(1, |seq| seq + 1)
}

/// What sealed a window: the rewrite that parked its log under
/// `archive/<id>/`. Recorded beside the file, because the archive is the old
/// log and cannot say why it was replaced.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SealedBy {
    /// The turns were summarized away.
    Compaction,
    /// The turns were cut off.
    Rewind,
    /// Written before this build recorded the reason, or replaced by a path
    /// that did not drop messages.
    #[default]
    #[serde(other)]
    Unknown,
}

impl SealedBy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Compaction => "compaction",
            Self::Rewind => "rewind",
        }
    }
}

/// An archived window without its messages, so listing windows never parses
/// a transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveWindow {
    pub seq: u64,
    pub sealed_at: u64,
    pub sealed_by: SealedBy,
}

/// What sealed an archive, written next to it as `<seq>.meta`.
#[derive(Serialize, Deserialize)]
struct ArchiveMeta {
    #[serde(default)]
    sealed_by: SealedBy,
    #[serde(default)]
    sealed_at: u64,
}

/// The session's archived windows, oldest first.
fn archives_oldest_first(archive_dir: &Path) -> Vec<ArchiveWindow> {
    let Ok(entries) = fs::read_dir(archive_dir) else {
        return Vec::new();
    };
    let mut windows: Vec<ArchiveWindow> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !is_jsonl(&path) {
                return None;
            }
            let meta = read_archive_meta(&path);
            Some(ArchiveWindow {
                seq: path.file_stem()?.to_str()?.parse().ok()?,
                sealed_at: meta.sealed_at,
                sealed_by: meta.sealed_by,
            })
        })
        .collect();
    windows.sort_unstable_by_key(|window| window.seq);
    windows
}

fn archive_meta_path(archive: &Path) -> PathBuf {
    archive.with_extension(ARCHIVE_META_EXT)
}

/// An archive written before the sidecar existed answers `Unknown` and the
/// time its file was last written, which is the closest thing to a seal time
/// it still holds.
fn read_archive_meta(archive: &Path) -> ArchiveMeta {
    fs::read(archive_meta_path(archive))
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_else(|| ArchiveMeta {
            sealed_by: SealedBy::Unknown,
            sealed_at: file_signature(archive).map_or(0, |(_, mtime_ms)| mtime_ms / MS_PER_SECOND),
        })
}

fn write_archive_meta(archive: &Path, sealed_by: SealedBy, sealed_at: u64) {
    let meta = ArchiveMeta {
        sealed_by,
        sealed_at,
    };
    let path = archive_meta_path(archive);
    let written = serde_json::to_vec(&meta)
        .map_err(StorageError::from)
        .and_then(|data| atomic_write(&path, &data));
    match written {
        Ok(()) => crate::sync_parent_dir(&path),
        Err(e) => warn!(
            error = %e,
            archive = %archive.display(),
            "cannot record what sealed a session archive"
        ),
    }
}

impl SessionLog {
    /// Starts the file over: writes the whole log through a rename, so a crash
    /// mid-write leaves the old one intact, then claims the cwd index and
    /// sweeps pre-jsonl leftovers. A rewrite that drops messages (compaction,
    /// rewind) parks the previous file under `archive/<id>/` first, and the
    /// archives go only when the session is deleted. The only
    /// way to get a usable cursor onto a file this process did not write: a
    /// cursor read back from disk describes the session that was loaded, never
    /// the live one.
    ///
    /// Drops the claim's own cursor, since its file is the one renamed over.
    pub fn rewrite<M, U, T>(
        dir: &Path,
        claim: &SessionClaim,
        session: &Session<M, U, T>,
    ) -> Result<Self, SessionError>
    where
        M: LoggedMessage + Serialize + DeserializeOwned,
        U: Serialize,
        T: Serialize,
    {
        claim.forget_cursor();
        claim.allows(session.id)?;
        let log = Self::write_canonical(dir, claim, session, false)?;
        update_cwd_index(dir, &session.cwd, session.id)?;
        Ok(log)
    }

    /// [`Self::rewrite`] without claiming the cwd index: migrating a legacy
    /// file on load must not make that session the cwd's latest. When it fails,
    /// the file it was to replace is still there.
    fn write_canonical<M, U, T>(
        dir: &Path,
        claim: &SessionClaim,
        session: &Session<M, U, T>,
        is_kept: bool,
    ) -> Result<Self, SessionError>
    where
        M: LoggedMessage + Serialize + DeserializeOwned,
        U: Serialize,
        T: Serialize,
    {
        create_private_dirs(dir).map_err(StorageError::from)?;
        let path = jsonl_path(dir, session.id);
        let tmp = temp_path(&path);

        let mut tmp_file = private_file(&tmp).map_err(StorageError::from)?;
        let file = write_full_session(&mut tmp_file, session)
            .and_then(|()| {
                // Opened before the rename, after which nothing may fail.
                let file = OpenOptions::new().append(true).open(&tmp);
                let file = file.map_err(StorageError::from)?;
                // Last thing before the rename: only a write that lands may
                // archive the log it replaces.
                archive_if_dropping(dir, claim, session, is_kept);
                fs::rename(&tmp, &path).map_err(StorageError::from)?;
                *claim.lock_saved() = Some(Saved {
                    drops: session.drops,
                    loaded: None,
                    has_unread: false,
                });
                Ok(file)
            })
            .inspect_err(|_| remove_temp(claim, &path))?;
        crate::sync_parent_dir(&path);

        if let Err(e) = remove_legacy_files(dir, session.id) {
            warn!(error = %e, "legacy session files remain after rewrite");
        }
        Ok(Self::cursor_from(session, path, file))
    }

    pub fn session_id(&self) -> MakiId {
        self.session_id
    }

    /// The claim looks redundant, since a log only comes from [`Self::rewrite`],
    /// which took one. It is here so a log kept after its claim was dropped
    /// cannot append.
    pub fn append<M, U, T>(
        &mut self,
        claim: &SessionClaim,
        session: &Session<M, U, T>,
    ) -> Result<(), SessionError>
    where
        M: Serialize,
        U: Serialize,
        T: Serialize,
    {
        claim.allows(session.id)?;
        self.require_same_id(session)?;
        self.ensure_appendable(session)?;

        let mut buf = Vec::new();
        let mut new_msg_count = self.saved_msg_count;
        let mut new_tool_ids = Vec::new();

        for msg in &session.messages[self.saved_msg_count..] {
            append_record(&mut buf, &LogRecord::<&M, &U, &T>::Msg { d: msg })?;
            new_msg_count += 1;
        }

        for (id, output) in &session.tool_outputs {
            if !self.saved_tool_ids.contains(id) {
                append_record(
                    &mut buf,
                    &LogRecord::<&M, &U, &T>::Out {
                        id: id.clone(),
                        d: output,
                    },
                )?;
                new_tool_ids.push(id.clone());
            }
        }

        let mut new_sub_counts: Vec<(String, usize)> = Vec::new();
        for (sub_id, msgs) in &session.subagent_messages {
            let saved = self.saved_sub_msg_counts.get(sub_id).copied().unwrap_or(0);
            for msg in &msgs[saved..] {
                append_record(
                    &mut buf,
                    &LogRecord::<&M, &U, &T>::SubMsg {
                        sub: sub_id.clone(),
                        d: msg,
                    },
                )?;
            }
            if msgs.len() > saved {
                new_sub_counts.push((sub_id.clone(), msgs.len()));
            }
        }

        let frame_changed = session.frame != self.saved_frame;
        if frame_changed && let Some(frame) = &session.frame {
            append_frame::<M, U, T>(&mut buf, frame)?;
        }

        let meta = meta_record(session)?;
        if buf.is_empty() && meta == self.saved_meta {
            return Ok(());
        }
        buf.extend_from_slice(&meta);

        if let Err(e) = write_synced(&mut self.file, &buf) {
            // A failed write can leave partial bytes; roll back to the last
            // record boundary so the file matches the unadvanced cursors and
            // a retry appends cleanly instead of duplicating records. Should
            // that fail too, the length tells and the retry starts over.
            let _ = roll_back(&self.file, self.saved_len);
            return Err(StorageError::from(e).into());
        }

        self.saved_len += buf.len() as u64;
        self.appends += 1;
        self.saved_msg_count = new_msg_count;
        self.saved_tool_ids.extend(new_tool_ids);
        for (sub_id, count) in new_sub_counts {
            self.saved_sub_msg_counts.insert(sub_id, count);
        }
        self.saved_meta = meta;
        if frame_changed {
            self.saved_frame = session.frame.clone();
        }

        Ok(())
    }

    fn cursor_from<M, U, T>(session: &Session<M, U, T>, path: PathBuf, file: File) -> Self
    where
        M: Serialize,
        U: Serialize,
        T: Serialize,
    {
        let saved_len = file.metadata().map(|m| m.len()).unwrap_or_default();
        Self {
            session_id: session.id,
            path,
            file,
            saved_epoch: session.epoch,
            saved_rewrites: session.rewrites,
            saved_len,
            saved_msg_count: session.messages.len(),
            appends: 0,
            saved_tool_ids: session.tool_outputs.keys().cloned().collect(),
            saved_sub_msg_counts: sub_msg_snapshot(&session.subagent_messages),
            saved_meta: meta_record(session).unwrap_or_default(),
            saved_frame: session.frame.clone(),
        }
    }

    fn require_same_id<M, U, T>(&self, session: &Session<M, U, T>) -> Result<(), SessionError> {
        if session.id != self.session_id {
            return Err(SessionError::IdMismatch {
                log_id: self.session_id,
                given_id: session.id,
            });
        }
        Ok(())
    }

    /// Ok only while every cursor still describes the file, which is what makes
    /// `saved_len` the file length and the rest of the cursors its content, and
    /// while appending is still cheaper than starting the file over.
    fn ensure_appendable<M, U, T>(&self, session: &Session<M, U, T>) -> Result<(), SessionError> {
        let held = self.file.metadata().ok();
        let named = fs::metadata(&self.path).ok();
        let is_named = held
            .as_ref()
            .zip(named.as_ref())
            .is_some_and(|(held, named)| is_same_file(held, named));
        let reason = if session.epoch != self.saved_epoch || session.rewrites != self.saved_rewrites
        {
            EPOCH_CHANGED
        } else if !is_named {
            FILE_REPLACED
        } else if held.is_none_or(|held| held.len() != self.saved_len) {
            FILE_CHANGED_UNDERNEATH
        } else if self.appends >= MAX_APPENDS {
            LOG_BLOATED
        } else if session.frame.is_none() && self.saved_frame.is_some() {
            FRAME_DROPPED
        } else if self.cursor_ahead(session) {
            // Nothing shrinks a session without minting a new epoch, so this
            // should never fire. It stays because the slices in `append` would
            // panic instead of corrupting if it ever does.
            CURSOR_AHEAD
        } else {
            return Ok(());
        };
        Err(SessionError::LogDiverged { reason })
    }

    /// Whether what goes by the log's name was written by another process. An
    /// equal length means our own file, on a filesystem whose inodes change.
    fn is_replaced(&self) -> bool {
        let Ok((held, named)) = self.file.metadata().and_then(|held| {
            let named = fs::metadata(&self.path)?;
            Ok((held, named))
        }) else {
            return false;
        };
        !is_same_file(&held, &named) && named.len() != self.saved_len
    }

    fn cursor_ahead<M, U, T>(&self, session: &Session<M, U, T>) -> bool {
        self.saved_msg_count > session.messages.len()
            || self
                .saved_tool_ids
                .iter()
                .any(|id| !session.tool_outputs.contains_key(id))
            || self.saved_sub_msg_counts.iter().any(|(sub, &count)| {
                session
                    .subagent_messages
                    .get(sub)
                    .is_none_or(|msgs| count > msgs.len())
            })
    }
}

/// Whether the open file is still the one its path names. One that is not takes
/// every write and keeps none.
#[cfg(unix)]
fn is_same_file(held: &Metadata, named: &Metadata) -> bool {
    (held.dev(), held.ino()) == (named.dev(), named.ino())
}

/// The standard library has no file id for these systems, so the length has to do.
#[cfg(not(unix))]
fn is_same_file(held: &Metadata, named: &Metadata) -> bool {
    held.len() == named.len()
}

fn write_synced(file: &mut File, buf: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    if let Some(fault) = tests::FAULT.get() {
        return fault.strike(file, buf);
    }
    file.write_all(buf)?;
    file.sync_data()
}

fn roll_back(file: &File, len: u64) -> io::Result<()> {
    #[cfg(test)]
    if tests::FAULT.get().is_some_and(|fault| fault.keeps_the_rest) {
        return Err(ErrorKind::Other.into());
    }
    file.set_len(len)
}

fn append_frame<M, U, T>(buf: &mut Vec<u8>, frame: &Arc<StoredFrame>) -> Result<(), SessionError>
where
    M: Serialize,
    U: Serialize,
    T: Serialize,
{
    append_record(
        buf,
        &LogRecord::<&M, &U, &T>::Frame {
            d: Arc::clone(frame),
        },
    )
}

fn meta_record<M, U, T>(session: &Session<M, U, T>) -> Result<Vec<u8>, SessionError>
where
    M: Serialize,
    U: Serialize,
    T: Serialize,
{
    let mut buf = Vec::new();
    append_record(
        &mut buf,
        &LogRecord::<&M, &U, &T>::Meta {
            title: session.title.clone(),
            token_usage: &session.token_usage,
            updated_at: session.updated_at,
            subagents: session.subagents.clone(),
            usage_by_spec: session.usage_by_spec.clone(),
            usage_by_model: HashMap::new(),
            meta: session.meta.clone(),
        },
    )?;
    Ok(buf)
}

fn write_full_session<M, U, T>(
    file: &mut File,
    session: &Session<M, U, T>,
) -> Result<(), SessionError>
where
    M: Serialize,
    U: Serialize,
    T: Serialize,
{
    let mut buf = Vec::new();
    append_record(
        &mut buf,
        &LogRecord::<&M, &U, &T>::Header {
            v: LOG_FORMAT_VERSION,
            id: session.id,
            model: session.model.clone(),
            cwd: session.cwd.clone(),
            created_at: session.created_at,
        },
    )?;
    for msg in session.messages.iter() {
        append_record(&mut buf, &LogRecord::<&M, &U, &T>::Msg { d: msg })?;
    }
    for (id, output) in &session.tool_outputs {
        append_record(
            &mut buf,
            &LogRecord::<&M, &U, &T>::Out {
                id: id.clone(),
                d: output,
            },
        )?;
    }
    for (sub_id, msgs) in &session.subagent_messages {
        for msg in msgs.iter() {
            append_record(
                &mut buf,
                &LogRecord::<&M, &U, &T>::SubMsg {
                    sub: sub_id.clone(),
                    d: msg,
                },
            )?;
        }
    }
    if let Some(frame) = &session.frame {
        append_frame::<M, U, T>(&mut buf, frame)?;
    }
    buf.extend_from_slice(&meta_record(session)?);
    write_synced(file, &buf).map_err(StorageError::from)?;
    Ok(())
}

fn append_record<R: Serialize>(buf: &mut Vec<u8>, record: &R) -> Result<(), SessionError> {
    serde_json::to_writer(&mut *buf, record).map_err(StorageError::from)?;
    buf.push(b'\n');
    Ok(())
}

/// What a line is that failed the strict `LogRecord` parse. A torn one is none of
/// these, since only whole JSON parses.
#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum RawTag {
    Header {
        id: String,
    },
    Out {
        d: Value,
    },
    Frame,
    Meta,
    #[serde(other)]
    Other,
}

/// A newer log is refused whole rather than read record by record: the
/// records this build cannot parse would be skipped, and its next rewrite
/// would make that loss permanent.
fn check_log_format(v: u32) -> Result<(), SessionError> {
    if v > LOG_FORMAT_VERSION {
        return Err(SessionError::NewerLogFormat { found: v });
    }
    if v < OLDEST_LOG_FORMAT_VERSION {
        return Err(SessionError::VersionMismatch {
            found: v,
            expected: LOG_FORMAT_VERSION,
        });
    }
    Ok(())
}

/// Rows written before spec keys used to sit next to their `provider/id`
/// twin and split one model's spend across two rows. The old field name is
/// the format marker - every key in it predates spec keys, even when the
/// model id itself contains a slash - so each one gains the session's own
/// provider, the same assumption the per-model cost always made. A spec with
/// no provider half keeps the rows verbatim rather than misattributing them.
fn rekey_bare_usage(
    model: &str,
    spec_rows: &mut HashMap<String, StoredTokenUsage>,
    bare_rows: HashMap<String, StoredTokenUsage>,
) {
    let Some((provider, _)) = model.split_once('/') else {
        spec_rows.extend(bare_rows);
        return;
    };
    for (id, usage) in bare_rows {
        *spec_rows.entry(format!("{provider}/{id}")).or_default() += usage;
    }
}

/// The session, and whether the log has records it lacks that a newer build could
/// read. Unknown fields do not count: they are only added where an older build may
/// lose them, and the logs of older builds have some that were retired since.
fn load_jsonl<M, U, T>(
    data: &[u8],
    display_path: &str,
) -> Result<(Session<M, U, T>, bool), SessionError>
where
    M: DeserializeOwned + TitleSource,
    U: DeserializeOwned + Default,
    T: DeserializeOwned,
{
    let mut line_count = 0usize;

    let mut id: Option<MakiId> = None;
    let mut model = String::new();
    let mut cwd = String::new();
    let mut created_at = 0u64;
    let mut messages: Vec<M> = Vec::new();
    let mut tool_outputs = HashMap::new();
    let mut subagent_messages: HashMap<String, Vec<M>> = HashMap::new();
    let mut title = DEFAULT_TITLE.to_string();
    let mut token_usage = U::default();
    let mut updated_at = 0u64;
    let mut subagents = Vec::new();
    let mut usage_by_spec = HashMap::new();
    let mut usage_by_model = HashMap::new();
    let mut meta = SessionMeta::default();
    let mut frame = None;
    let mut got_header = false;
    let mut described = 0usize;
    let mut has_unread = false;
    // Of these only the last one counts.
    let mut is_frame_unread = false;
    let mut is_meta_unread = false;

    for line in data.split(|&b| b == b'\n') {
        line_count += 1;
        if line.is_empty() {
            continue;
        }
        let record: LogRecord<M, U, T> = match serde_json::from_slice(line) {
            Ok(r) => r,
            Err(e) => {
                match serde_json::from_slice(line) {
                    Ok(RawTag::Header { id: raw_id }) => {
                        if !got_header && let Err(source) = raw_id.parse::<MakiId>() {
                            return Err(SessionError::CorruptHeaderId {
                                path: display_path.to_string(),
                                raw_id,
                                source,
                            });
                        }
                    }
                    Ok(RawTag::Out { d }) => {
                        has_unread |= RETIRED_OUTPUTS.iter().all(|name| d.get(name).is_none());
                    }
                    Ok(RawTag::Frame) => is_frame_unread = true,
                    Ok(RawTag::Meta) => is_meta_unread = true,
                    Ok(RawTag::Other) => has_unread = true,
                    Err(_) => {}
                }
                warn!(
                    path = display_path,
                    error = %e,
                    line = line_count,
                    "skipping unrecognized JSONL record",
                );
                continue;
            }
        };
        match record {
            LogRecord::Header {
                v,
                id: h_id,
                model: h_model,
                cwd: h_cwd,
                created_at: h_created,
            } => {
                check_log_format(v)?;
                id = Some(h_id);
                model = h_model;
                cwd = h_cwd;
                created_at = h_created;
                got_header = true;
            }
            LogRecord::Msg { d } => messages.push(d),
            LogRecord::Out { id: out_id, d } => {
                tool_outputs.insert(out_id, Arc::new(d));
            }
            LogRecord::SubMsg { sub, d } => {
                subagent_messages.entry(sub).or_default().push(d);
            }
            LogRecord::Frame { d } => {
                frame = Some(d);
                is_frame_unread = false;
            }
            LogRecord::Meta {
                title: m_title,
                token_usage: m_usage,
                updated_at: m_updated,
                subagents: m_subagents,
                usage_by_spec: m_usage_by_spec,
                usage_by_model: m_usage_by_model,
                meta: m_meta,
            } => {
                title = m_title;
                token_usage = m_usage;
                updated_at = m_updated;
                subagents = m_subagents;
                usage_by_spec = m_usage_by_spec;
                usage_by_model = m_usage_by_model;
                meta = m_meta;
                described = messages.len();
                is_meta_unread = false;
            }
        }
    }

    // A write cut short can keep messages and lose the meta record behind them,
    // so what the meta says of its transcript is settled here for every reader.
    for message in &messages[described..] {
        // Without its id nobody would answer the model.
        for id in message.receipts() {
            if !meta.pending_background.contains(id) {
                meta.pending_background.push(id.clone());
            }
        }
        // The queue names no message, so a prompt goes by its text. It takes
        // one item with it, since the same words can wait there twice.
        let queue = &mut meta.queued_messages;
        if let Some(prompt) = message.first_user_text()
            && let Some(landed) = queue.iter().position(|queued| queued == prompt)
        {
            queue.remove(landed);
        }
    }
    meta.pending_background
        .retain(|id| !is_answered(&messages, id));

    // Not `NotFound`: the file is there and this is the user's only copy of
    // whatever is in it. A caller that creates a session when nothing was ever
    // written must not take this for an empty slot.
    let id = id.ok_or_else(|| SessionError::MissingHeader {
        path: display_path.to_string(),
    })?;

    rekey_bare_usage(&model, &mut usage_by_spec, usage_by_model);

    let session = Session {
        version: SESSION_VERSION,
        id,
        title,
        cwd,
        model,
        messages: Arc::new(messages),
        token_usage,
        tool_outputs,
        subagent_messages: subagent_messages
            .into_iter()
            .map(|(id, msgs)| (id, Arc::new(msgs)))
            .collect(),
        subagents,
        usage_by_spec,
        meta,
        frame,
        created_at,
        updated_at,
        revision: 0,
        content_revision: 0,
        epoch: next_epoch(),
        rewrites: 0,
        sealed_by: SealedBy::Unknown,
        drops: 0,
    };
    Ok((session, has_unread || is_frame_unread || is_meta_unread))
}

// -- CWD index --

fn load_cwd_index(dir: &Path) -> HashMap<String, String> {
    fs::read(dir.join(CWD_INDEX_FILE))
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

/// The directories sessions were recorded in, most recently used first and at
/// most `limit` of them.
///
/// The index is append only and the caller pays filesystem work per entry, so
/// a limit is what keeps a long history off a startup path. Order comes from
/// the session id, which is a UUIDv7 and carries the time it was made, so a
/// history over the limit keeps the directories somebody still works in. A
/// legacy v4 id has no time in it and sorts last.
///
/// Keys go through `canonical_key`, because the index holds whatever string a
/// session was saved with while callers compare against canonicalized paths: a
/// symlinked home would otherwise hide a folder's own history from it. A key
/// that is not valid UTF-8 is dropped, because the callers store what they get
/// back as text and a lossy path must never stand in for a real one.
pub(crate) fn recorded_cwds(sessions_dir: &Path, limit: usize) -> Vec<String> {
    let mut entries: Vec<(Option<(u64, u32)>, String)> = load_cwd_index(sessions_dir)
        .into_iter()
        .map(|(cwd, session_id)| (session_time(&session_id), cwd))
        .collect();
    entries.sort_unstable_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    entries.truncate(limit);
    entries
        .into_iter()
        .filter_map(|(_, cwd)| canonical_key(Path::new(&cwd)).to_str().map(str::to_owned))
        .collect()
}

/// The newest session for `cwd`, settled from the index and headers so no
/// transcript is parsed before the caller has claimed the right to write it.
fn latest_id_in(cwd: &str, dir: &Path) -> Result<Option<MakiId>, SessionError> {
    let cached = load_cwd_index(dir)
        .remove(cwd)
        .and_then(|s| match s.parse::<MakiId>() {
            Ok(id) => Some(id),
            Err(e) => {
                warn!(error = %e, cwd, "indexed session id unparseable; rescanning");
                None
            }
        });
    if let Some(id) = cached {
        match locate_session_file(dir, id).is_some() {
            true => return Ok(Some(id)),
            false => warn!(cwd, session_id = %id, "indexed session missing on disk; rescanning"),
        }
    }

    Ok(scan_headers(Some(cwd), dir)?
        .into_iter()
        .max_by_key(|s| s.updated_at)
        .map(|s| s.id))
}

fn session_time(session_id: &str) -> Option<(u64, u32)> {
    let id: MakiId = session_id.parse().ok()?;
    Some(Uuid::from_bytes(*id.as_bytes()).get_timestamp()?.to_unix())
}

fn update_cwd_index(dir: &Path, cwd: &str, session_id: MakiId) -> Result<(), StorageError> {
    let mut index = load_cwd_index(dir);
    let id_str = session_id.to_string();
    if index.get(cwd).is_some_and(|v| *v == id_str) {
        return Ok(());
    }
    index.insert(cwd.to_string(), id_str);
    atomic_write(&dir.join(CWD_INDEX_FILE), &serde_json::to_vec(&index)?)
}

fn jsonl_path(dir: &Path, id: MakiId) -> PathBuf {
    dir.join(format!("{id}.jsonl"))
}

/// Where a rewrite of `log` goes before the rename.
fn temp_path(log: &Path) -> PathBuf {
    log.with_extension("jsonl.tmp")
}

/// Clears what a rewrite of `log` left behind. Without a lock another process
/// can be writing it, and what is no plain file never came from a rewrite.
fn remove_temp(claim: &SessionClaim, log: &Path) {
    let tmp = temp_path(log);
    let is_ours = claim.0.lock.is_some()
        && fs::symlink_metadata(&tmp).is_ok_and(|metadata| metadata.is_file());
    if is_ours && let Err(e) = fs::remove_file(&tmp) {
        warn!(error = %e, path = %tmp.display(), "temp file of a session remains");
    }
}

fn is_jsonl(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "jsonl")
}

fn remove_legacy_files(dir: &Path, id: MakiId) -> Result<bool, SessionError> {
    let mut removed = false;
    for legacy in find_legacy_files(dir, id) {
        removed |= try_remove(&legacy)?;
    }
    Ok(removed)
}

/// Moving a legacy-named file to its canonical name is a write like any other,
/// so it needs a claim. A plain read has none to lend and takes its own. A
/// session another process owns is left for that process to migrate.
fn migrate_legacy<M, U, T>(dir: &Path, session: &Session<M, U, T>, held: Option<&SessionClaim>)
where
    M: LoggedMessage + Serialize + DeserializeOwned,
    U: Serialize,
    T: Serialize,
{
    let claim = match held {
        Some(claim) => claim.clone(),
        None => match SessionClaim::acquire_in(session.id, dir) {
            Ok(claim) => claim,
            Err(e) => {
                info!(error = %e, session_id = %session.id, "legacy session left for its writer to migrate");
                return;
            }
        },
    };
    if let Err(e) = claim
        .allows(session.id)
        .and_then(|()| SessionLog::write_canonical(dir, &claim, session, false).map(drop))
    {
        warn!(error = %e, "failed migrate to canonical jsonl; keeping legacy file");
    }
}

fn try_remove(path: &Path) -> Result<bool, StorageError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn remove_from_cwd_index(dir: &Path, session_id: MakiId) -> Result<(), StorageError> {
    let mut index = load_cwd_index(dir);
    let before = index.len();
    index.retain(|_, v| v.parse::<MakiId>() != Ok(session_id));
    if index.len() != before {
        atomic_write(&dir.join(CWD_INDEX_FILE), &serde_json::to_vec(&index)?)?;
    }
    Ok(())
}

// -- Header scanning for session list --

#[derive(Deserialize)]
struct JsonlHeader {
    v: u32,
    id: MakiId,
    cwd: String,
    #[serde(default)]
    created_at: u64,
}

/// What the session list reads of a `meta` record.
#[derive(Deserialize)]
struct ListedMeta {
    title: String,
    updated_at: u64,
}

/// Cached scan result for one session file, keyed by file name and validated
/// by (size, mtime): stale entries are rescanned, deleted files pruned.
/// `header: None` marks files that failed to scan (wrong version, foreign
/// format), so they are not re-read on every list either.
#[derive(Serialize, Deserialize)]
struct ScanCacheEntry {
    size: u64,
    mtime_ms: u64,
    header: Option<ScannedHeader>,
}

#[derive(Serialize, Deserialize)]
struct ScannedHeader {
    id: MakiId,
    cwd: String,
    title: String,
    updated_at: u64,
}

impl ScanCacheEntry {
    /// An older build kept no time for a file with a torn end, which sorted it
    /// last for good. One that has no time either has none to find.
    fn is_timeless(&self) -> bool {
        self.mtime_ms >= MS_PER_SECOND && self.header.as_ref().is_some_and(|h| h.updated_at == 0)
    }
}

type ScanCache = HashMap<String, ScanCacheEntry>;

fn load_scan_cache(dir: &Path) -> ScanCache {
    fs::read(dir.join(SCAN_CACHE_FILE))
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

fn file_signature(path: &Path) -> Option<(u64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)?;
    Some((meta.len(), mtime_ms))
}

fn scan_headers(cwd: Option<&str>, dir: &Path) -> Result<Vec<SessionSummary>, StorageError> {
    let mut cache = load_scan_cache(dir);
    let mut fresh = ScanCache::new();
    let mut dirty = false;
    let mut out = Vec::new();
    for path in session_entries(dir)? {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some((size, mtime_ms)) = file_signature(&path) else {
            continue;
        };
        let entry = match cache.remove(name) {
            Some(e) if e.size == size && e.mtime_ms == mtime_ms && !e.is_timeless() => e,
            _ => {
                dirty = true;
                ScanCacheEntry {
                    size,
                    mtime_ms,
                    header: scan_jsonl_header(&path, mtime_ms / MS_PER_SECOND),
                }
            }
        };
        if let Some(h) = &entry.header
            && cwd.is_none_or(|c| h.cwd == c)
        {
            out.push(SessionSummary {
                id: h.id,
                title: normalize_title(&h.title),
                cwd: h.cwd.clone(),
                updated_at: h.updated_at,
            });
        }
        fresh.insert(name.to_owned(), entry);
    }
    // Leftover cache entries belong to deleted files; rewriting prunes them.
    if (dirty || !cache.is_empty())
        && let Ok(data) = serde_json::to_vec(&fresh)
        && let Err(e) = atomic_write(&dir.join(SCAN_CACHE_FILE), &data)
    {
        warn!(error = %e, "failed to write session scan cache");
    }
    Ok(out)
}

const TAIL_BUF: u64 = 4096;

fn read_header<H: DeserializeOwned>(file: &File) -> Option<H> {
    let mut line = String::new();
    BufReader::new(file).read_line(&mut line).ok()?;
    serde_json::from_str(line.trim_end()).ok()
}

/// `written_at` is the time of a session whose log tells none.
fn scan_jsonl_header(path: &Path, written_at: u64) -> Option<ScannedHeader> {
    let mut file = File::open(path).ok()?;
    let header: JsonlHeader = read_header(&file)?;
    check_log_format(header.v).ok()?;

    let ListedMeta { title, updated_at } = read_last_meta(&mut file).unwrap_or(ListedMeta {
        title: DEFAULT_TITLE.to_string(),
        updated_at: 0,
    });

    Some(ScannedHeader {
        id: header.id,
        cwd: header.cwd,
        title,
        updated_at: match updated_at {
            0 => written_at,
            told => told,
        },
    })
}

/// The last meta record that parses. Every write ends in one, so a whole log
/// answers from its tail. Only a log with a torn end is read further up.
fn read_last_meta<R: DeserializeOwned>(file: &mut File) -> Option<R> {
    let len = file.seek(SeekFrom::End(0)).ok()?;
    let mut tail = TAIL_BUF.min(len);
    loop {
        file.seek(SeekFrom::End(-(tail as i64))).ok()?;
        let mut buf = vec![0u8; tail as usize];
        file.read_exact(&mut buf).ok()?;

        // The window can start inside a record, which then has no prefix to
        // find.
        let found = buf
            .rsplit(|&b| b == b'\n')
            .filter(|line| line.starts_with(META_PREFIX))
            .find_map(|line| serde_json::from_slice(line).ok());
        if found.is_some() || tail >= len {
            return found;
        }
        tail = (tail * 2).min(len);
    }
}

/// One session's usage as a report needs it: when it started, where it ran,
/// the model it recorded, the per-model breakdown the last `meta` recorded, and
/// the session total.
///
/// `usage_by_spec` is re-keyed the way a load re-keys it (`provider/model`
/// keys) and is empty for sessions saved before per-model accounting existed.
/// `model` is the header's model spec, the only name
/// a breakdownless session's usage has. `total` is the session's cumulative
/// `token_usage`; it matches the sum of `usage_by_spec` whenever a breakdown is
/// present, and is what a report falls back to for the sessions that have
/// none. It carries tokens only - cost lives on the per-model entries, never
/// here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionUsage {
    pub id: MakiId,
    pub cwd: String,
    pub created_at: u64,
    pub model: String,
    pub usage_by_spec: HashMap<String, StoredTokenUsage>,
    pub total: StoredTokenUsage,
}

/// The `meta` record's `token_usage` field: the agent `TokenUsage` serde shape
/// (`*_tokens`), distinct from [`StoredTokenUsage`]'s bare field names. Cost is
/// not part of it, so this reads to a token-only [`StoredTokenUsage`].
#[derive(Debug, Default, Deserialize)]
struct ScanTokenUsage {
    #[serde(default, rename = "input_tokens")]
    input: u64,
    #[serde(default, rename = "output_tokens")]
    output: u64,
    #[serde(default, rename = "cache_creation_input_tokens")]
    cache_creation: u64,
    #[serde(default, rename = "cache_read_input_tokens")]
    cache_read: u64,
}

impl From<ScanTokenUsage> for StoredTokenUsage {
    fn from(t: ScanTokenUsage) -> Self {
        Self {
            input: t.input,
            output: t.output,
            cache_creation: t.cache_creation,
            cache_read: t.cache_read,
            cost: None,
            subsidised_list_cost: None,
        }
    }
}

/// The header line, as [`scan_usage_jsonl`] reads it. Unlike the list scan's
/// header this carries `model`, which the legacy per-model re-key needs.
#[derive(Deserialize)]
struct UsageScanHeader {
    v: u32,
    id: MakiId,
    model: String,
    cwd: String,
    #[serde(default)]
    created_at: u64,
}

/// The usage fields of a session's `meta` record, before the legacy map is
/// re-keyed into the spec map. The caller re-keys once it has the header model.
#[derive(Deserialize)]
struct UsageMeta {
    #[serde(default)]
    usage_by_spec: HashMap<String, StoredTokenUsage>,
    #[serde(default)]
    usage_by_model: HashMap<String, StoredTokenUsage>,
    #[serde(default)]
    token_usage: Option<ScanTokenUsage>,
}

fn scan_usage_jsonl(path: &Path) -> Option<SessionUsage> {
    let mut file = File::open(path).ok()?;
    let header: UsageScanHeader = read_header(&file)?;
    check_log_format(header.v).ok()?;

    let UsageMeta {
        mut usage_by_spec,
        usage_by_model,
        token_usage,
    } = read_last_meta(&mut file)?;
    rekey_bare_usage(&header.model, &mut usage_by_spec, usage_by_model);

    Some(SessionUsage {
        id: header.id,
        cwd: header.cwd,
        created_at: header.created_at,
        model: header.model,
        usage_by_spec,
        total: token_usage.map_or_default(StoredTokenUsage::from),
    })
}

/// Every session's usage, for reports. Reads only each file's header and last
/// `meta` record - never message bodies - and writes nothing, so running it
/// never touches the session directory. Files that fail to scan are skipped.
pub fn scan_usage(dir: &Path) -> Result<Vec<SessionUsage>, StorageError> {
    let mut out = Vec::new();
    for path in session_entries(dir)? {
        if let Some(usage) = scan_usage_jsonl(&path) {
            out.push(usage);
        }
    }
    Ok(out)
}

/// [`scan_usage`] over every session in the state directory.
pub fn usage_all(dir: &StateDir) -> Result<Vec<SessionUsage>, StorageError> {
    scan_usage(&dir.ensure_subdir(SESSIONS_DIR)?)
}

fn session_entries(dir: &Path) -> Result<Vec<PathBuf>, StorageError> {
    Ok(fs::read_dir(dir)?
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|p| is_jsonl(p))
        .collect())
}

fn find_legacy_files(dir: &Path, id: MakiId) -> Vec<PathBuf> {
    let canonical = id.to_string();
    session_entries(dir)
        .unwrap_or_default()
        .into_iter()
        .filter(|p| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s != canonical && s.parse::<MakiId>() == Ok(id))
        })
        .collect()
}

fn locate_session_file(dir: &Path, id: MakiId) -> Option<PathBuf> {
    let path = jsonl_path(dir, id);
    if path.exists() {
        return Some(path);
    }
    find_legacy_files(dir, id).into_iter().next()
}

/// See [`load_jsonl`].
fn load_session_at<M, U, T>(path: &Path) -> Result<(Session<M, U, T>, bool), SessionError>
where
    M: DeserializeOwned + TitleSource,
    U: DeserializeOwned + Default,
    T: DeserializeOwned,
{
    let data = fs::read(path).map_err(StorageError::from)?;
    let _intern = crate::intern::Scope::enter();
    let (mut session, has_unread): (Session<M, U, T>, bool) =
        load_jsonl(&data, &path.display().to_string())?;
    session.title = normalize_title(&session.title);
    Ok((session, has_unread))
}

// -- Session impl --

impl<M, U, T> Session<M, U, T> {
    /// How much it holds of what a cut can take.
    fn sizes(&self) -> [usize; 4] {
        let said = self.subagent_messages.values();
        [
            self.messages.len(),
            self.tool_outputs.len(),
            self.subagents.len(),
            said.map(|messages| messages.len()).sum(),
        ]
    }
}

impl<M, U, T> Session<M, U, T>
where
    M: LoggedMessage + Serialize + DeserializeOwned + TitleSource + Clone,
    U: Serialize + DeserializeOwned + Default,
    T: Serialize + DeserializeOwned,
{
    pub fn new(model: &str, cwd: &str) -> Self {
        let now = now_epoch();
        Self {
            version: SESSION_VERSION,
            id: MakiId::generate(),
            title: DEFAULT_TITLE.into(),
            cwd: cwd.into(),
            model: model.into(),
            messages: Arc::default(),
            token_usage: U::default(),
            tool_outputs: HashMap::new(),
            subagent_messages: HashMap::new(),
            subagents: Vec::new(),
            usage_by_spec: HashMap::new(),
            meta: SessionMeta {
                mode: Some(StoredMode::Build),
                ..Default::default()
            },
            frame: None,
            created_at: now,
            updated_at: now,
            revision: 0,
            content_revision: 0,
            epoch: next_epoch(),
            rewrites: 0,
            sealed_by: SealedBy::Unknown,
            drops: 0,
        }
    }

    pub fn messages(&self) -> &[M] {
        &self.messages
    }

    /// The transcript itself rather than a copy, for a reader that keeps it
    /// past the borrow.
    pub fn shared_messages(&self) -> &Arc<Vec<M>> {
        &self.messages
    }

    pub fn take_messages(self) -> Vec<M> {
        Arc::unwrap_or_clone(self.messages)
    }

    /// Takes the transcript and leaves the session empty. It is for a caller
    /// that runs on the messages and later writes back into the session, which
    /// would otherwise have to copy every message to hold both.
    pub fn drain_messages(&mut self) -> Vec<M> {
        Arc::unwrap_or_clone(std::mem::take(&mut self.messages))
    }

    pub fn tool_outputs(&self) -> &HashMap<String, Arc<T>> {
        &self.tool_outputs
    }

    pub fn frame(&self) -> Option<&Arc<StoredFrame>> {
        self.frame.as_ref()
    }

    /// For owners that write whole transcripts instead of mirroring a
    /// [`HistorySnapshot`].
    pub fn set_frame(&mut self, frame: Option<Arc<StoredFrame>>) {
        if self.frame == frame {
            return;
        }
        self.frame = frame;
        self.touch();
    }

    pub fn subagent_messages(&self) -> &HashMap<String, Arc<Vec<M>>> {
        &self.subagent_messages
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn content_revision(&self) -> u64 {
        self.content_revision
    }

    fn touch(&mut self) {
        self.content_revision += 1;
        self.touch_soft();
    }

    /// Only UI state moved, so the write can wait for company. Everything a
    /// crash would lose for good goes through `touch`, which is the default a
    /// new mutator gets by not thinking about it.
    fn touch_soft(&mut self) {
        self.updated_at = now_epoch();
        self.revision += 1;
    }

    /// Every append cursor into the log is void from here on. Counted in
    /// `rewrites`, which snapshot adoption never touches, so a same-frame
    /// `set_history` cannot erase the void before the writer sees it.
    fn rewrite(&mut self) {
        self.rewrites += 1;
        self.touch();
    }

    /// [`Self::rewrite`] for local changes to `messages`: they also leave the
    /// producer's run, so the epoch is minted fresh. Once this state is
    /// saved, re-adopting a stale run snapshot keeps diverging instead of
    /// splicing its tail onto a rewound log.
    fn rewrite_messages(&mut self) {
        self.epoch = next_epoch();
        self.rewrite();
    }

    /// This transcript as a session of its own, under a new id and in the
    /// directory the forking run works in, so `--continue` there finds the fork
    /// and the original keeps its own place in the index.
    ///
    /// Everything the transcript needs to render travels along, tool outputs
    /// and subagent histories included. Spending does not: the fork is billed
    /// for the turns it runs, and counting the original's again would bill them
    /// twice. The epoch is minted fresh because no append cursor into the file
    /// this was read from says anything about the new one.
    ///
    /// The fork runs beside the original, so nothing the original still owns
    /// can be shared. Queued prompts and the draft stay behind, or they could
    /// be sent in both. The plan is copied into a file of its own, or planning
    /// in one would write over the other's. The title says it is a fork, or a
    /// list would show two of the same name.
    pub fn fork(mut self, id: MakiId, cwd: &str, storage: &StateDir) -> Result<Self, StorageError> {
        self.meta.queued_messages.clear();
        self.meta.input_draft = None;
        self.meta.input_draft_writers = None;
        if let Some(plan_path) = &mut self.meta.plan_path {
            let own_path = plans::new_plan_path(storage)?;
            // A plan mode session that has not written its plan yet has no file.
            if let Err(e) = fs::copy(&*plan_path, &own_path)
                && e.kind() != ErrorKind::NotFound
            {
                return Err(e.into());
            }
            *plan_path = own_path.to_string_lossy().into_owned();
        }
        self.update_title_if_default(None);
        // An empty one still takes its name from its first prompt.
        if !self.is_untitled() {
            self.title.insert_str(0, FORK_TITLE_PREFIX);
        }
        self.id = id;
        self.cwd = cwd.into();
        self.token_usage = U::default();
        self.usage_by_spec.clear();
        self.created_at = now_epoch();
        self.rewrite_messages();
        Ok(self)
    }

    pub fn push_message(&mut self, msg: M) {
        Arc::make_mut(&mut self.messages).push(msg);
        self.touch();
    }

    pub fn replace_messages(&mut self, messages: Vec<M>)
    where
        M: PartialEq,
    {
        if drops_messages(&self.messages, &messages) {
            self.drop_for(SealedBy::Compaction);
        }
        self.messages = Arc::new(messages);
        self.rewrite_messages();
    }

    pub fn truncate_messages(&mut self, len: usize) {
        if len >= self.messages.len() {
            return;
        }
        Arc::make_mut(&mut self.messages).truncate(len);
        self.drop_for(SealedBy::Rewind);
        self.rewrite_messages();
    }

    /// Adopting a producer's snapshot inherits its run token, so the log's
    /// cursors survive exactly when the snapshot was an append. True when it
    /// was a compaction.
    fn set_history(&mut self, snapshot: &HistorySnapshot<M>) -> bool
    where
        M: PartialEq,
    {
        let compacted = self.loses_turns_to(snapshot);
        if compacted {
            self.drop_for(SealedBy::Compaction);
        }
        self.adopt(snapshot);
        compacted
    }

    /// Whether adopting `snapshot` drops turns. Only compaction takes them from a
    /// producer's history. A snapshot from the same run is an append, so it skips
    /// the compare.
    pub fn loses_turns_to(&self, snapshot: &HistorySnapshot<M>) -> bool
    where
        M: PartialEq,
    {
        snapshot.epoch != self.epoch && drops_messages(&self.messages, &snapshot.messages)
    }

    /// Whether it lost something `older`, an earlier state of it, still has. Then
    /// a writer that skips that one leaves it out of the archive.
    pub fn has_dropped_since(&self, older: &Self) -> bool {
        self.drops != older.drops
    }

    fn drop_for(&mut self, reason: SealedBy) {
        self.sealed_by = reason;
        self.drops += 1;
    }

    fn adopt(&mut self, snapshot: &HistorySnapshot<M>) {
        self.messages = Arc::clone(&snapshot.messages);
        self.frame = snapshot.frame.clone();
        self.epoch = snapshot.epoch;
        self.touch();
        // The title comes from the messages, so it goes stale exactly when
        // they move.
        self.update_title_if_default(snapshot.title_source.as_deref());
    }

    fn has_adopted(&self, snapshot: &HistorySnapshot<M>) -> bool {
        Arc::ptr_eq(&self.messages, &snapshot.messages)
            && self.frame.as_ref().map(Arc::as_ptr) == snapshot.frame.as_ref().map(Arc::as_ptr)
    }

    /// Adopts the history the session was opened with: its own, which the open
    /// named and repaired. The repair can drop a result no call asked for, and
    /// that is no compaction, so nothing is pruned.
    pub fn adopt_opened(this: &mut Arc<Self>, opened: &HistorySnapshot<M>)
    where
        U: Clone,
        T: Clone,
    {
        if !this.has_adopted(opened) {
            Arc::make_mut(this).adopt(opened);
        }
    }

    /// Applies everything the owner mirrors from live state. It takes an `Arc`
    /// and checks for a real change first because `Arc::make_mut` deep-copies
    /// the whole session while the writer still holds the last snapshot, and an
    /// idle session should not pay for that every frame.
    ///
    /// {running} is what a compaction hands [`Self::prune_orphans`] as roots.
    pub fn checkpoint(
        this: &mut Arc<Self>,
        history: Option<&HistorySnapshot<M>>,
        meta: SessionMeta,
        token_usage: U,
        tool_ids: impl Fn(&M) -> Vec<String>,
        running: impl FnOnce() -> Vec<String>,
    ) where
        M: Clone + PartialEq,
        U: PartialEq + Clone,
        T: Clone,
    {
        let history = history.filter(|h| !this.has_adopted(h));
        if history.is_none() && this.meta == meta && this.token_usage == token_usage {
            return;
        }
        let session = Arc::make_mut(this);
        // Safe to drop here: the rewrite parks the old log first.
        if history.is_some_and(|snapshot| session.set_history(snapshot)) {
            session.prune_orphans(running(), tool_ids);
        }
        session.set_meta(meta);
        session.set_token_usage(token_usage);
    }

    /// A change under an existing id is not expressible as an append, so it
    /// voids the cursors; a new id is a pure append.
    pub fn insert_tool_output(&mut self, id: String, output: Arc<T>) {
        if self.tool_outputs.insert(id, output).is_some() {
            self.rewrite();
        } else {
            self.touch();
        }
    }

    /// A transcript that only grew is appended like the main log. A plugin
    /// task hands its whole history over after every prompt, so without this
    /// each prompt would rewrite the session file. Anything else (a
    /// compaction, a rewritten turn) still starts the file over, and a
    /// replacement drops the outputs only the replaced copy used, the way a
    /// compaction of the main log drops the state of its dropped turns.
    pub fn set_subagent_messages(
        &mut self,
        id: String,
        msgs: Vec<M>,
        tool_ids: impl Fn(&M) -> Vec<String>,
    ) where
        M: PartialEq,
    {
        let stale = match self.subagent_messages.get(&id) {
            Some(old) if msgs.starts_with(old) => {
                if msgs.len() == old.len() {
                    return;
                }
                None
            }
            // A subagent that compacted leaves its internal tool ids
            // behind, and nothing else ever reads a replaced transcript,
            // so their outputs go now and not into every later archive.
            Some(old) => Some(Self::lost_ids(old, &msgs, &tool_ids)),
            None => None,
        };
        self.subagent_messages.insert(id, Arc::new(msgs));
        match stale {
            Some(stale) => {
                self.drop_outputs(stale, tool_ids);
                self.rewrite();
            }
            None => self.touch(),
        }
    }

    /// What a transcript that went had as outputs. A subagent forked from the
    /// chat starts with the chat's messages, so what is named elsewhere stays.
    fn drop_outputs(&mut self, mut stale: HashSet<String>, tool_ids: impl Fn(&M) -> Vec<String>) {
        let beside = self.subagent_messages.values().flat_map(|msgs| msgs.iter());
        for id in self.messages.iter().chain(beside).flat_map(tool_ids) {
            stale.remove(&id);
        }
        self.tool_outputs.retain(|id, _| !stale.contains(id));
    }

    fn set_token_usage(&mut self, usage: U)
    where
        U: PartialEq,
    {
        if self.token_usage == usage {
            return;
        }
        self.token_usage = usage;
        self.touch();
    }

    pub fn set_meta(&mut self, meta: SessionMeta) {
        if self.meta == meta {
            return;
        }
        self.meta = meta;
        self.touch_soft();
    }

    pub fn subagents(&self) -> &[StoredSubagent] {
        &self.subagents
    }

    pub fn set_subagents(&mut self, subagents: Vec<StoredSubagent>) {
        if self.subagents == subagents {
            return;
        }
        self.subagents = subagents;
        self.touch();
    }

    /// An append cannot take a transcript back out of the log, so this is a
    /// rewrite. The subagent's tool outputs live in the shared map and are
    /// most of its weight, so they go too.
    pub fn remove_subagent(&mut self, id: &str, tool_ids: impl Fn(&M) -> Vec<String>) {
        let removed = self.subagent_messages.remove(id);
        if let Some(msgs) = &removed {
            let stale = msgs.iter().flat_map(&tool_ids).collect();
            self.drop_outputs(stale, tool_ids);
        }
        let len = self.subagents.len();
        self.subagents.retain(|sa| sa.tool_use_id != id);
        if removed.is_some() || self.subagents.len() != len {
            self.rewrite();
        }
    }

    /// The tool ids `new` loses against `old`.
    fn lost_ids(old: &[M], new: &[M], tool_ids: &impl Fn(&M) -> Vec<String>) -> HashSet<String> {
        let kept: HashSet<String> = new.iter().flat_map(tool_ids).collect();
        old.iter()
            .flat_map(tool_ids)
            .filter(|id| !kept.contains(id))
            .collect()
    }

    pub fn usage_by_spec(&self) -> &HashMap<String, StoredTokenUsage> {
        &self.usage_by_spec
    }

    /// For settling costs on load; every other write goes through
    /// [`Self::add_model_usage`].
    pub fn usage_by_spec_mut(&mut self) -> &mut HashMap<String, StoredTokenUsage> {
        self.touch();
        &mut self.usage_by_spec
    }

    /// Nothing named it yet, so the next prompt does.
    pub fn is_untitled(&self) -> bool {
        self.title == DEFAULT_TITLE
    }

    pub fn set_title(&mut self, title: String) {
        if self.title == title {
            return;
        }
        self.title = title;
        self.touch();
    }

    /// Header field: appends never rewrite the header, so the change voids
    /// the cursors to force a full rewrite.
    pub fn set_cwd(&mut self, cwd: String) {
        if self.cwd == cwd {
            return;
        }
        self.cwd = cwd;
        self.rewrite();
    }

    /// Header field, see [`Self::set_cwd`].
    pub fn set_model(&mut self, model: String) {
        if self.model == model {
            return;
        }
        self.model = model;
        self.rewrite();
    }

    pub fn add_model_usage(&mut self, model: &str, provider: &str, usage: StoredTokenUsage) {
        let key = if provider.is_empty() {
            model.to_owned()
        } else {
            format!("{provider}/{model}")
        };
        *self.usage_by_spec.entry(key).or_default() += usage;
        self.touch();
    }

    /// After `messages` loses turns (rewind, compaction), state keyed by
    /// tool_use_id can point at calls that no longer exist. On restore that
    /// shows up as ghost subagent tabs and leaked tool outputs, and every later
    /// rewrite and archive would carry them again.
    ///
    /// {roots} name what the messages cannot: a task a plugin runs beside the
    /// chat, or the calls of a running one, whose outputs are stored before the
    /// transcript that names them.
    ///
    /// If you add another field keyed by tool_use_id, prune it here too.
    pub fn prune_orphans(
        &mut self,
        roots: impl IntoIterator<Item = String>,
        tool_ids: impl Fn(&M) -> Vec<String>,
    ) {
        let mut reached: HashSet<String> = self.messages.iter().flat_map(&tool_ids).collect();
        reached.extend(roots);

        // A kept transcript can own further tasks.
        let mut before = 0;
        while reached.len() > before {
            before = reached.len();
            for sa in &self.subagents {
                if let Some(call) = &sa.parent_call
                    && reached.contains(call)
                {
                    reached.insert(sa.tool_use_id.clone());
                }
            }
            for (id, msgs) in &self.subagent_messages {
                if reached.contains(id) {
                    reached.extend(msgs.iter().flat_map(&tool_ids));
                }
            }
        }

        let held = self.sizes();
        self.subagent_messages.retain(|id, _| reached.contains(id));
        self.subagents
            .retain(|sa| reached.contains(&sa.tool_use_id));
        self.tool_outputs.retain(|id, _| reached.contains(id));
        self.drops += u64::from(self.sizes() != held);
        self.rewrite();
    }

    pub fn save(&mut self, claim: &SessionClaim, dir: &StateDir) -> Result<(), SessionError> {
        let sessions_dir = dir.ensure_subdir(SESSIONS_DIR)?;
        self.save_to(claim, &sessions_dir)
    }

    pub fn save_to(&mut self, claim: &SessionClaim, dir: &Path) -> Result<(), SessionError> {
        self.updated_at = now_epoch();
        SessionLog::rewrite(dir, claim, self)?;
        Ok(())
    }

    pub fn load(id: MakiId, dir: &StateDir) -> Result<Self, SessionError> {
        let sessions_dir = dir.ensure_subdir(SESSIONS_DIR)?;
        Self::load_from(id, &sessions_dir)
    }

    /// Whether the id names a session on disk, without paying to parse it. A
    /// file that exists but no longer loads still answers `true`, because the
    /// question callers ask is "would writing here destroy something". Asking
    /// must not create the directory it looks in, so this is the one entry
    /// point that joins the path instead of ensuring it.
    pub fn exists(id: MakiId, dir: &StateDir) -> bool {
        locate_session_file(&dir.path().join(SESSIONS_DIR), id).is_some()
    }

    /// The session's archived windows, oldest first, labeled with the
    /// sequence numbers their filenames carry and what sealed each one. Reads
    /// only names and sidecars, so it never parses a transcript and never
    /// creates the directory it looks in.
    pub fn archive_windows(id: MakiId, dir: &StateDir) -> Vec<ArchiveWindow> {
        Self::archive_windows_in(id, &dir.path().join(SESSIONS_DIR))
    }

    pub fn archive_windows_in(id: MakiId, dir: &Path) -> Vec<ArchiveWindow> {
        archives_oldest_first(&dir.join(ARCHIVE_DIR).join(id.to_string()))
    }

    /// One archived window by the sequence number its filename carries.
    pub fn archive(id: MakiId, seq: u64, dir: &StateDir) -> Result<Option<Self>, SessionError> {
        Self::archive_in(id, seq, &dir.path().join(SESSIONS_DIR))
    }

    pub fn archive_in(id: MakiId, seq: u64, dir: &Path) -> Result<Option<Self>, SessionError> {
        let path = dir
            .join(ARCHIVE_DIR)
            .join(id.to_string())
            .join(format!("{seq}.jsonl"));
        if !path.exists() {
            return Ok(None);
        }
        load_session_at(&path).map(|(session, _)| Some(session))
    }

    /// When the session began, from its header record alone. `None` when the
    /// file is missing or its header no longer parses.
    pub fn started_at(id: MakiId, dir: &StateDir) -> Option<u64> {
        Self::started_at_in(id, &dir.path().join(SESSIONS_DIR))
    }

    pub fn started_at_in(id: MakiId, dir: &Path) -> Option<u64> {
        let path = locate_session_file(dir, id)?;
        let header: JsonlHeader = read_header(&File::open(path).ok()?)?;
        Some(header.created_at)
    }

    pub fn load_from(id: MakiId, dir: &Path) -> Result<Self, SessionError> {
        Self::read_from(id, dir, None)
    }

    /// Reads a session this process means to write, lock first. Reading first
    /// leaves a window for someone to replace the transcript before the claim.
    /// It also means a conflict shows up before the user has typed anything.
    pub fn claim_and_load(
        id: MakiId,
        dir: &StateDir,
    ) -> Result<(Self, SessionClaim), SessionError> {
        Self::claim_and_load_from(id, &dir.ensure_subdir(SESSIONS_DIR)?)
    }

    pub fn claim_and_load_from(
        id: MakiId,
        dir: &Path,
    ) -> Result<(Self, SessionClaim), SessionError> {
        let claim = SessionClaim::acquire_in(id, dir)?;
        let session = Self::read_from(id, dir, Some(&claim))?;
        Ok((session, claim))
    }

    /// Rereads a session under a claim this process already holds. Claiming
    /// again would conflict with ourselves, and letting go first would let
    /// another process in.
    pub fn load_claimed(claim: &SessionClaim, dir: &StateDir) -> Result<Self, SessionError> {
        Self::read_from(claim.id(), &dir.ensure_subdir(SESSIONS_DIR)?, Some(claim))
    }

    /// A held claim is passed down so a legacy migration, which is a write,
    /// does not try to take a lock this process already has.
    fn read_from(
        id: MakiId,
        dir: &Path,
        claim: Option<&SessionClaim>,
    ) -> Result<Self, SessionError> {
        let Some(path) = locate_session_file(dir, id) else {
            return Err(StorageError::NotFound(id.to_string()).into());
        };
        let (session, has_unread) = load_session_at::<M, U, T>(&path)?;
        if let Some(claim) = claim {
            *claim.lock_saved() = Some(Saved {
                drops: session.drops,
                loaded: Some(session.sizes()),
                has_unread,
            });
        }
        if path != jsonl_path(dir, id) {
            migrate_legacy(dir, &session, claim);
        }
        Ok(session)
    }

    pub fn list(cwd: &str, dir: &StateDir) -> Result<Vec<SessionSummary>, SessionError> {
        let sessions_dir = dir.ensure_subdir(SESSIONS_DIR)?;
        Self::list_in(cwd, &sessions_dir)
    }

    pub fn list_in(cwd: &str, dir: &Path) -> Result<Vec<SessionSummary>, SessionError> {
        let mut summaries = scan_headers(Some(cwd), dir)?;
        summaries.sort_unstable_by_key(|s| Reverse(s.updated_at));
        Ok(summaries)
    }

    pub fn list_all(dir: &StateDir) -> Result<Vec<SessionSummary>, SessionError> {
        let sessions_dir = dir.ensure_subdir(SESSIONS_DIR)?;
        Self::list_all_in(&sessions_dir)
    }

    pub fn list_all_in(dir: &Path) -> Result<Vec<SessionSummary>, SessionError> {
        let mut summaries = scan_headers(None, dir)?;
        summaries.sort_unstable_by_key(|s| Reverse(s.updated_at));
        Ok(summaries)
    }

    /// What `--continue` resolves to. The id comes from headers alone, so the
    /// transcript is only parsed under the lock.
    pub fn claim_latest(
        cwd: &str,
        dir: &StateDir,
    ) -> Result<Option<(Self, SessionClaim)>, SessionError> {
        Self::claim_latest_in(cwd, &dir.ensure_subdir(SESSIONS_DIR)?)
    }

    pub fn claim_latest_in(
        cwd: &str,
        dir: &Path,
    ) -> Result<Option<(Self, SessionClaim)>, SessionError> {
        let Some(id) = latest_id_in(cwd, dir)? else {
            return Ok(None);
        };
        Self::claim_and_load_from(id, dir).map(Some)
    }

    /// The session `--continue` points at, claiming nothing. For a run that
    /// writes somewhere else and only needs to know what to copy.
    pub fn latest_id(cwd: &str, dir: &StateDir) -> Result<Option<MakiId>, SessionError> {
        latest_id_in(cwd, &dir.ensure_subdir(SESSIONS_DIR)?)
    }

    /// Reads a session another process may be writing, to copy it. Takes no
    /// lock and never writes: a legacy file stays for its owner to migrate, and
    /// a torn last line is dropped in memory like on any load.
    pub fn read_only(id: MakiId, dir: &StateDir) -> Result<Self, SessionError> {
        Self::read_only_from(id, &dir.path().join(SESSIONS_DIR))
    }

    pub fn read_only_from(id: MakiId, dir: &Path) -> Result<Self, SessionError> {
        let path =
            locate_session_file(dir, id).ok_or_else(|| StorageError::NotFound(id.to_string()))?;
        load_session_at(&path).map(|(session, _)| session)
    }

    /// See [`derived_title`].
    pub fn update_title_if_default(&mut self, typed: Option<&str>) {
        if let Some(title) = derived_title(&self.title, typed, &self.messages) {
            self.set_title(title);
        }
    }

    pub fn delete(claim: &SessionClaim, dir: &StateDir) -> Result<(), SessionError> {
        let sessions_dir = dir.ensure_subdir(SESSIONS_DIR)?;
        Self::delete_from(claim, &sessions_dir)?;
        // Bash logs moved under data/<id>. Sweep the old location too.
        let task_logs = session_task_logs_dir(dir.path(), claim.id());
        if let Err(e) = fs::remove_dir_all(&task_logs)
            && e.kind() != ErrorKind::NotFound
        {
            warn!(error = %e, session_id = %claim.id(), "task logs remain after delete");
        }
        Ok(())
    }

    pub fn delete_from(claim: &SessionClaim, dir: &Path) -> Result<(), SessionError> {
        let id = claim.id();
        // The lock file stays. Another holder of this claim may still write the
        // id, and the last one to let go removes it.
        claim.forget_cursor();
        let path = jsonl_path(dir, id);
        remove_temp(claim, &path);
        let mut removed = try_remove(&path)?;
        removed |= remove_legacy_files(dir, id)?;
        // Backups and plugin data, not the session: failing to sweep them
        // must not fail a delete whose log is already gone, and their
        // presence alone does not make a session exist.
        for kind in [ARCHIVE_DIR, DATA_DIR] {
            if let Err(e) = fs::remove_dir_all(dir.join(kind).join(id.to_string()))
                && e.kind() != ErrorKind::NotFound
            {
                warn!(error = %e, dir = kind, session_id = %id, "session files remain after delete");
            }
        }
        // The usage ledger outlives the session on purpose. A report reads it
        // as a spending record, so clearing out old chats must not make an
        // earlier month look cheaper.
        if !removed {
            return Err(StorageError::NotFound(id.to_string()).into());
        }
        remove_from_cwd_index(dir, id)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io;
    use std::process;

    use super::Effort;
    use super::MESSAGE_ID_FIELD;
    use super::StoredFrame;
    use super::StoredThinking;
    use super::StoredTokenUsage;
    use super::ThinkingParseError;
    #[cfg(unix)]
    use super::canonical_key;
    use super::read_owner;
    use super::{
        ARCHIVE_DIR, CWD_INDEX_FILE, DATA_DIR, DEFAULT_TITLE, FORK_TITLE_PREFIX, LOG_BLOATED,
        MAX_APPENDS, MAX_TITLE_LEN, MS_PER_SECOND, MSG_PREFIX, SESSION_VERSION, SESSIONS_DIR,
        SealedBy, StoredSubagent, TAIL_BUF, file_signature, generate_title, is_jsonl, jsonl_path,
        load_cwd_index, lock_path, locks_dir, next_epoch, normalize_title, temp_path,
        update_cwd_index, write_full_session,
    };
    use super::{
        ArchiveWindow, HistorySnapshot, LOG_FORMAT_VERSION, LoggedMessage, NEWER_LOG_FORMAT,
        OLDEST_LOG_FORMAT_VERSION, SCAN_CACHE_FILE, Session, SessionClaim, SessionError,
        SessionLog, SessionMeta, StorageError, StoredWriters, TitleSource, check_log_format,
        scan_usage,
    };
    use crate::StateDir;
    use crate::frame::PromptFacts;
    use crate::id::MakiId;
    use crate::paths::session_task_logs_dir;
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, HashMap};
    use std::fs::{self, File, OpenOptions};
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::UNIX_EPOCH;
    use tempfile::TempDir;
    use test_case::test_case;

    type TestSession = Session<Value, Value, Value>;

    /// How an append fails.
    #[derive(Clone, Copy)]
    pub(super) struct Fault {
        /// How much of it the disk takes before it is full. All of it when the
        /// sync is what fails.
        takes: Option<usize>,
        /// What it took cannot be cut off again.
        pub(super) keeps_the_rest: bool,
    }

    impl Fault {
        pub(super) fn strike(self, file: &mut File, buf: &[u8]) -> io::Result<()> {
            match self.takes {
                Some(taken) => {
                    file.write_all(&buf[..taken])?;
                    Err(io::Error::new(io::ErrorKind::StorageFull, FULL_DISK))
                }
                None => {
                    file.write_all(buf)?;
                    Err(io::Error::other(BAD_SYNC))
                }
            }
        }
    }

    thread_local! {
        pub(super) static FAULT: Cell<Option<Fault>> = const { Cell::new(None) };
    }

    const NO_COMPACTION: &str = "an open is no compaction";
    const BESIDE: [&str; 2] = ["session-monitor", "nested-task"];
    const LEGACY_HEX_ID: &str = "550e8400-e29b-41d4-a716-446655440000";
    const SONNET_COST: f64 = 0.42;
    const HAIKU_COST: f64 = 0.08;
    const TAMPERED_TITLE: &str = "tampered cached title";
    const LOCK_WHILE_HELD: &str = "a held claim is a lock file another process can see";
    const NO_ORPHAN_LOCK: &str = "an id with no transcript must not leave a lock behind";
    const LEGACY_LOCK_KEPT: &str = "a transcript under a legacy name still needs its lock file";
    const UNCLAIMED: &str = "a session nothing else is writing";
    const READ_UNDER_CLAIM: &str = "the transcript must be read under a claim still held";
    const SHARED_CLAIM_HELD: &str = "a claim is held until its last clone drops";
    const BUSY_ONLY_WHILE_HELD: &str = "a session is busy exactly while another claim holds it";
    const OWNER_NAMED: &str = "a busy session must name the process that holds it";
    const OWNER_FORGOTTEN: &str = "a claim let go must not leave its pid behind";
    const PENDING_DRAFT: &str = "half typed thought";
    const QUEUED_PROMPT: &str = "and then the tests";
    const FORK_PLAN: &str = "1. split the parser";
    /// Two of these already break the byte budget.
    const EXISTING_ARCHIVE_SEQ: u64 = 7;
    const ALL_RECORDED: usize = usize::MAX;
    const FRAME_TAG: &str = r#""t":"frame""#;
    const FRAME_SYSTEM: &str = "system";
    const NEXT_FRAME_SYSTEM: &str = "system after compaction";
    const LATE_MCP_TOOLS: [&str; 3] = ["github__search", "linear__issue", "sentry__events"];
    /// Into the appends of [`a_failed_append_hides_nothing`], whose first record
    /// is some 80 bytes long and the next one 30.
    const HALF_A_RECORD: usize = 40;
    const RECORD_AND_A_HALF: usize = 100;
    const FULL_DISK: &str = "no space left";
    #[cfg(unix)]
    const ONLY_THEIRS: &str = "what another process wrote is archived, once, and nothing else";
    const TEMP_LEFT: &str = "a temp file goes exactly when no other process can be writing it";
    const STILL_GROWS: &str = "a log that cannot be rewritten must still take appends";
    const BAD_SYNC: &str = "the disk did not take it";
    const NOTHING_HIDDEN: &str = "a failed append must hide nothing that is written after it";
    const HALF_RECORD: &str = "a failed append must leave no half record in the file";
    #[cfg(unix)]
    const NOT_IN_VAIN: &str = "a write must land in the file the session is read from";
    #[cfg(unix)]
    const STAYS_DELETED: &str = "a session another process deleted must not come back";
    const WALKED: &str = "a checkpoint that only appends must not walk the transcript";
    #[cfg(unix)]
    const OWNER_ONLY: &str = "a transcript is for its owner alone";
    const NOT_LAST_FOR_GOOD: &str = "a torn session must still sort by its time";
    const TYPED_PROMPT: &str = "fix the login bug";
    const REWRITTEN_PROMPT: &str = "memories: the login uses OAuth. fix the login bug";
    const NEWER_RECORD: &str = "{\"t\":\"hologram\",\"d\":{}}\n";
    const NEWER_META: &str = "{\"t\":\"meta\",\"title\":\"t\",\"token_usage\":null,\"updated_at\":1,\"mode\":\"review\"}\n";
    const NEWER_FRAME: &str = "{\"t\":\"frame\",\"d\":{\"system\":[]}}\n";
    const META: &str = "{\"t\":\"meta\",\"title\":\"t\",\"token_usage\":null,\"updated_at\":1}\n";
    const FRAME: &str = "{\"t\":\"frame\",\"d\":{\"system\":\"s\",\"fingerprint\":\"f\"}}\n";
    const KEPT_AS_FOUND: &str = "what this build cannot read is archived as it was found, once";
    const NOTHING_TO_KEEP: &str = "a rewrite that loses nothing must not archive";

    impl TitleSource for Value {
        fn first_user_text(&self) -> Option<&str> {
            if self.get("role")?.as_str()? != "user" {
                return None;
            }
            self.get("content")?.as_array()?.iter().find_map(|b| {
                if b.get("type")?.as_str()? == "text" {
                    let text = b.get("text")?.as_str()?;
                    (!text.is_empty()).then_some(text)
                } else {
                    None
                }
            })
        }
    }

    impl LoggedMessage for Value {
        fn ends_compaction_head(&self) -> bool {
            self.get("compaction").is_some()
        }

        fn without_thinking(&self) -> Self {
            let mut message = self.clone();
            if let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) {
                content.retain(|block| block["type"] != "thinking");
            }
            message
        }
    }

    fn user_message(text: &str) -> Value {
        text_message("user", text)
    }

    /// The test messages carry no tool calls, so a checkpoint never finds
    /// ids it dropped and leaves all state alone.
    fn no_tool_ids(_: &Value) -> Vec<String> {
        Vec::new()
    }

    fn assistant_message(text: &str) -> Value {
        text_message("assistant", text)
    }

    fn text_message(role: &str, text: &str) -> Value {
        serde_json::json!({
            "role": role,
            "content": [{"type": "text", "text": text}]
        })
    }

    fn claim_id(dir: &Path, id: MakiId) -> SessionClaim {
        SessionClaim::acquire_in(id, dir).expect(UNCLAIMED)
    }

    fn claim_for(dir: &Path, session: &TestSession) -> SessionClaim {
        claim_id(dir, session.id)
    }

    fn claim_in(dir: &StateDir, session: &TestSession) -> SessionClaim {
        SessionClaim::acquire(session.id, dir).expect(UNCLAIMED)
    }

    fn claim_new_id(dir: &StateDir) -> SessionClaim {
        SessionClaim::acquire(MakiId::generate(), dir).expect(UNCLAIMED)
    }

    fn write_legacy_jsonl(path: &Path, session: &TestSession) {
        let mut file = std::fs::File::create(path).unwrap();
        write_full_session(&mut file, session).unwrap();
    }

    fn append_raw_msg(path: &Path, message: Value) {
        let record = serde_json::to_string(&serde_json::json!({"t":"msg","d": message})).unwrap();
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(record.as_bytes()).unwrap();
        file.write_all(b"\n").unwrap();
    }

    /// Compaction reaches the UI's writer as a smaller snapshot through
    /// `checkpoint`, and the state its dropped turns held must not ride the
    /// rewrite and every later archive.
    #[test]
    fn checkpoint_adoption_drops_state_orphaned_by_compaction() {
        fn ids(m: &Value) -> Vec<String> {
            m.as_str().into_iter().map(str::to_owned).collect()
        }
        let mut plain: TestSession = Session::new("model", "/p");
        plain.push_message("gone".into());
        plain.push_message("kept".into());
        plain.insert_tool_output("gone".into(), Arc::new(Value::Null));
        plain.insert_tool_output("kept".into(), Arc::new(Value::Null));
        let mut session = Arc::new(plain);
        let snapshot = HistorySnapshot::new(vec![Value::from("kept")]);
        let meta = session.meta.clone();

        Session::checkpoint(
            &mut session,
            Some(&snapshot),
            meta,
            Value::Null,
            ids,
            Vec::new,
        );

        assert!(session.tool_outputs().contains_key("kept"));
        assert!(!session.tool_outputs().contains_key("gone"));
    }

    /// A task moved to the background saves its transcript only when the
    /// prompt ends, so its ids stay unreachable from the log while it runs.
    /// An append prunes nothing, which keeps it alive across its parent's
    /// turns.
    #[test]
    fn checkpoint_adoption_keeps_state_of_runs_beside_the_chat() {
        fn ids(m: &Value) -> Vec<String> {
            m.as_str().into_iter().map(str::to_owned).collect()
        }
        let mut plain: TestSession = Session::new("model", "/p");
        plain.push_message("turn-one".into());
        plain
            .subagent_messages
            .insert("live-task".into(), Arc::new(vec![Value::from("live-tool")]));
        plain.insert_tool_output("live-task".into(), Arc::new(Value::Null));
        plain.insert_tool_output("live-tool".into(), Arc::new(Value::Null));
        let mut session = Arc::new(plain);
        let snapshot = HistorySnapshot::new(vec![Value::from("turn-one"), Value::from("turn-two")]);
        let meta = session.meta.clone();

        Session::checkpoint(
            &mut session,
            Some(&snapshot),
            meta,
            Value::Null,
            ids,
            Vec::new,
        );

        assert!(session.subagent_messages.contains_key("live-task"));
        assert!(session.tool_outputs().contains_key("live-task"));
        assert!(session.tool_outputs().contains_key("live-tool"));
    }

    fn said_ids(message: &Value) -> Vec<String> {
        message.as_str().into_iter().map(str::to_owned).collect()
    }

    /// A fork of the chat starts with the chat's messages, and when it goes the
    /// chat keeps its outputs.
    #[test_case(|session| session.remove_subagent("fork", said_ids) ; "forgotten")]
    #[test_case(|session| session.set_subagent_messages("fork".into(), Vec::new(), said_ids) ; "compacted")]
    fn a_fork_that_goes_leaves_the_outputs_of_its_chat(lose: fn(&mut TestSession)) {
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message("of-the-chat".into());
        let forked = vec!["of-the-chat".into(), "of-the-fork".into()];
        session.set_subagent_messages("fork".into(), forked, said_ids);
        for call in ["of-the-chat", "of-the-fork"] {
            session.insert_tool_output(call.into(), Arc::new(Value::Null));
        }

        lose(&mut session);

        let left: Vec<&String> = session.tool_outputs().keys().collect();
        assert_eq!(left, ["of-the-chat"]);
    }

    /// A subagent that compacts on its own replaces its transcript, and
    /// nothing reads a replaced copy again, so the outputs only it used go
    /// with it instead of riding every later archive.
    #[test]
    fn subagent_compaction_drops_the_outputs_it_lost() {
        fn ids(m: &Value) -> Vec<String> {
            m.as_str().into_iter().map(str::to_owned).collect()
        }
        let mut session: TestSession = Session::new("model", "/p");
        session.set_subagent_messages(
            "sub-1".into(),
            vec![Value::from("gone"), Value::from("kept")],
            ids,
        );
        session.insert_tool_output("gone".into(), Arc::new(Value::Null));
        session.insert_tool_output("kept".into(), Arc::new(Value::Null));

        session.set_subagent_messages("sub-1".into(), vec![Value::from("kept")], ids);
        assert!(!session.tool_outputs().contains_key("gone"));
        assert!(session.tool_outputs().contains_key("kept"));

        session.set_subagent_messages(
            "sub-1".into(),
            vec![Value::from("kept"), Value::from("more")],
            ids,
        );
        assert!(session.tool_outputs().contains_key("kept"));
    }

    #[test]
    fn prune_orphans_keeps_only_what_the_chat_or_a_root_reaches() {
        const ROOT: &str = "session-monitor";
        const BATCH: &str = "batch";
        let ids = |m: &Value| vec![m.as_str().unwrap().to_owned()];
        let tasks_parent_and_fate = [
            ("task-named", None, true),
            ("session-nested", Some(BATCH), true),
            ("session-nested-deeper", Some("session-nested-tool"), true),
            (ROOT, None, true),
            ("task-gone", None, false),
            ("session-gone", Some("batch-gone"), false),
            ("session-gone-deeper", Some("session-gone-tool"), false),
        ];
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message("task-named".into());
        session.push_message(BATCH.into());
        session.insert_tool_output("leftover".into(), Arc::new(Value::Null));
        for (task, _, _) in tasks_parent_and_fate {
            let tool = format!("{task}-tool");
            session.set_subagent_messages(task.into(), vec![Value::from(tool.as_str())], ids);
            session.insert_tool_output(tool, Arc::new(Value::Null));
        }
        // Deepest first, so a single pass would miss one.
        session.set_subagents(
            tasks_parent_and_fate
                .iter()
                .rev()
                .map(|(task, parent_call, _)| stored_task(task, None, *parent_call))
                .collect(),
        );

        session.prune_orphans([ROOT.to_owned()], ids);

        for (task, _, stays) in tasks_parent_and_fate {
            let found = [
                session.subagent_messages().contains_key(task),
                session.subagents().iter().any(|sa| sa.tool_use_id == task),
                session.tool_outputs().contains_key(&format!("{task}-tool")),
            ];
            assert_eq!(found, [stays; 3], "{task}");
        }
        assert!(!session.tool_outputs().contains_key("leftover"));
    }

    #[test]
    fn roundtrip_save_load() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession =
            Session::new("anthropic/claude-sonnet-4", "/home/test/project");
        session.push_message(user_message("hello"));
        session.set_subagent_messages(
            "tool-1".into(),
            vec![user_message("sub-prompt"), assistant_message("sub-reply")],
            no_tool_ids,
        );
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.id, session.id);
        assert_eq!(loaded.model, "anthropic/claude-sonnet-4");
        assert_eq!(loaded.cwd, "/home/test/project");
        assert_eq!(loaded.messages().len(), 1);
        assert_eq!(loaded.version, SESSION_VERSION);
        assert_eq!(loaded.subagent_messages["tool-1"].len(), 2);
    }

    /// A session file as a raw header line then a raw meta line, the shape every
    /// save leaves on disk. `scan_usage` reads exactly these two records.
    fn write_raw_session(path: &Path, header: Value, meta: Value) {
        let mut file = fs::File::create(path).unwrap();
        for record in [header, meta] {
            writeln!(file, "{}", serde_json::to_string(&record).unwrap()).unwrap();
        }
    }

    fn usage_session_file(dir: &Path, id: MakiId) -> PathBuf {
        dir.join(format!("{id}.jsonl"))
    }

    #[test]
    fn scan_usage_reads_header_and_last_meta() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let id = MakiId::generate();
        write_raw_session(
            &usage_session_file(dir, id),
            json!({"t":"header","v":LOG_FORMAT_VERSION,"id":id.to_string(),
                   "model":"anthropic/claude-sonnet-4","cwd":"/project","created_at":1000}),
            json!({"t":"meta","title":"t",
                   "token_usage":{"input_tokens":100,"output_tokens":20,
                                 "cache_creation_input_tokens":5,"cache_read_input_tokens":40},
                   "updated_at":2000,
                   "usage_by_spec":{"anthropic/claude-sonnet-4":
                       {"input":100,"output":20,"cache_creation":5,"cache_read":40,"cost":0.5}}}),
        );

        let usage = scan_usage(dir).unwrap();
        assert_eq!(usage.len(), 1);
        let u = &usage[0];
        assert_eq!(u.id, id);
        assert_eq!(u.cwd, "/project");
        assert_eq!(u.created_at, 1000);
        assert_eq!(u.model, "anthropic/claude-sonnet-4");
        let spec = &u.usage_by_spec["anthropic/claude-sonnet-4"];
        assert_eq!(spec.input, 100);
        assert_eq!(spec.cost, Some(0.5));
        assert_eq!(u.total.input, 100);
        // The session total carries tokens only; cost lives on the per-model rows.
        assert_eq!(u.total.cost, None);
    }

    #[test]
    fn the_last_meta_is_found_as_the_only_line_of_a_file() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("one.jsonl");
        fs::write(&path, b"{\"t\":\"meta\",\"title\":\"only\"}\n").unwrap();
        let mut file = File::open(&path).unwrap();
        let meta: Value = super::read_last_meta(&mut file).unwrap();
        assert_eq!(meta["title"], "only");
    }

    #[test]
    fn scan_usage_rekeys_legacy_bare_models() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let id = MakiId::generate();
        // A pre-usage_by_spec session: usage_by_model keyed by the bare model id.
        write_raw_session(
            &usage_session_file(dir, id),
            json!({"t":"header","v":LOG_FORMAT_VERSION,"id":id.to_string(),
                   "model":"anthropic/claude-sonnet-4","cwd":"/project","created_at":1000}),
            json!({"t":"meta","title":"t",
                   "token_usage":{"input_tokens":7,"output_tokens":3},"updated_at":2000,
                   "usage_by_model":{"claude-sonnet-4":{"input":7,"output":3}}}),
        );

        let usage = scan_usage(dir).unwrap();
        assert_eq!(usage.len(), 1);
        // The bare key picks up the header model's provider, as a load would.
        let spec = &usage[0].usage_by_spec["anthropic/claude-sonnet-4"];
        assert_eq!(spec.input, 7);
        assert_eq!(spec.output, 3);
    }

    #[test]
    fn scan_usage_keeps_total_for_breakdownless_sessions() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let id = MakiId::generate();
        // A session saved before per-model accounting: a total and no breakdown.
        write_raw_session(
            &usage_session_file(dir, id),
            json!({"t":"header","v":LOG_FORMAT_VERSION,"id":id.to_string(),
                   "model":"mistral/mistral-large","cwd":"/project","created_at":1000}),
            json!({"t":"meta","title":"t",
                   "token_usage":{"input_tokens":50,"output_tokens":10},"updated_at":2000}),
        );

        let usage = scan_usage(dir).unwrap();
        assert_eq!(usage.len(), 1);
        let u = &usage[0];
        assert!(u.usage_by_spec.is_empty());
        assert_eq!(u.model, "mistral/mistral-large");
        assert_eq!(u.total.input, 50);
        assert_eq!(u.total.output, 10);
    }

    #[test]
    fn scan_usage_skips_unscannable_files() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let good = MakiId::generate();
        write_raw_session(
            &usage_session_file(dir, good),
            json!({"t":"header","v":LOG_FORMAT_VERSION,"id":good.to_string(),
                   "model":"m","cwd":"/p","created_at":1}),
            json!({"t":"meta","title":"t","token_usage":{"input_tokens":1},
                   "updated_at":2}),
        );
        // A file whose header is not JSON is skipped, not fatal.
        fs::write(dir.join("broken.jsonl"), b"not json\n").unwrap();

        let usage = scan_usage(dir).unwrap();
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].id, good);
    }

    #[test]
    fn roundtrip_usage_by_spec() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("anthropic/claude-sonnet-4", "/project");
        session.add_model_usage(
            "claude-sonnet-4",
            "anthropic",
            super::StoredTokenUsage {
                input: 100,
                output: 20,
                cache_creation: 5,
                cache_read: 40,
                cost: Some(SONNET_COST),
                ..Default::default()
            },
        );
        session.add_model_usage(
            "claude-haiku-4",
            "anthropic",
            super::StoredTokenUsage {
                input: 30,
                output: 10,
                cost: Some(HAIKU_COST),
                ..Default::default()
            },
        );
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        let sonnet = &loaded.usage_by_spec()["anthropic/claude-sonnet-4"];
        assert_eq!(sonnet.input, 100);
        assert_eq!(sonnet.output, 20);
        assert_eq!(sonnet.cache_read, 40);
        assert_eq!(sonnet.total_input(), 145);
        assert_eq!(sonnet.cost, Some(SONNET_COST));
        assert_eq!(
            loaded.usage_by_spec()["anthropic/claude-haiku-4"].total(),
            40
        );
        assert_eq!(
            loaded.usage_by_spec()["anthropic/claude-haiku-4"].cost,
            Some(HAIKU_COST)
        );
    }

    /// Two providers serving one model id must stay two rows, so spend from one
    /// never lands under the other - the whole reason rows are keyed by spec.
    #[test]
    fn same_model_on_two_providers_stays_two_rows() {
        let mut session: TestSession = Session::new("anthropic/claude-sonnet-4", "/project");
        session.add_model_usage("claude-sonnet-4", "anthropic", usage(100, None));
        session.add_model_usage("claude-sonnet-4", "cliproxy", usage(30, None));
        assert_eq!(session.usage_by_spec().len(), 2);
        assert_eq!(
            session.usage_by_spec()["anthropic/claude-sonnet-4"].input,
            100
        );
        assert_eq!(
            session.usage_by_spec()["cliproxy/claude-sonnet-4"].input,
            30
        );
    }

    /// A per-model entry accumulates every turn for the life of the session.
    /// It has to keep counting past u32::MAX and round-trip that value, so a
    /// long `/usage` history never saturates.
    #[test]
    fn per_model_usage_counts_past_u32_max_and_roundtrips() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("anthropic/claude-sonnet-4", "/project");
        let mut acc = super::StoredTokenUsage {
            input: u32::MAX as u64,
            ..Default::default()
        };
        acc += super::StoredTokenUsage {
            input: 1_000,
            ..Default::default()
        };
        assert_eq!(acc.total(), u32::MAX as u64 + 1_000);
        session.add_model_usage("claude-sonnet-4", "anthropic", acc);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(
            loaded.usage_by_spec()["anthropic/claude-sonnet-4"].total(),
            u32::MAX as u64 + 1_000
        );
    }

    /// A turn that reports no price must not erase what was already billed.
    #[test_case(None, None, None ; "unpriced_stays_unpriced")]
    #[test_case(None, Some(SONNET_COST), Some(SONNET_COST) ; "first_price_starts_the_total")]
    #[test_case(Some(SONNET_COST), Some(HAIKU_COST), Some(SONNET_COST + HAIKU_COST) ; "priced_turns_accumulate")]
    #[test_case(Some(SONNET_COST), None, Some(SONNET_COST) ; "unpriced_turn_keeps_the_total")]
    fn add_cost_only_grows_a_total(
        mut total: Option<f64>,
        addend: Option<f64>,
        expected: Option<f64>,
    ) {
        super::add_cost(&mut total, addend);
        assert_eq!(total, expected);
    }

    fn usage(input: u64, cost: Option<f64>) -> super::StoredTokenUsage {
        super::StoredTokenUsage {
            input,
            cost,
            ..Default::default()
        }
    }

    fn saved_usage_by_spec(dir: &Path, id: MakiId) -> Value {
        let text = fs::read_to_string(jsonl_path(dir, id)).unwrap();
        let meta = text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|record| record["t"] == "meta")
            .expect("saved session has a meta record");
        meta["usage_by_spec"].clone()
    }

    /// Session files predate `cost`, so an entry without the key loads unpriced
    /// with its counters intact, and saving it back must not mint one: older
    /// builds still read these files.
    #[test]
    fn legacy_usage_entry_loads_unpriced_and_stays_that_way_on_disk() {
        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let json = format!(
            r#"{{"t":"header","v":2,"id":"{LEGACY_HEX_ID}","model":"m","cwd":"/","created_at":0}}
{{"t":"meta","title":"t","token_usage":null,"updated_at":0,"usage_by_model":{{"m":{{"input":7,"output":3}}}}}}"#
        );
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join(format!("{LEGACY_HEX_ID}.jsonl")), json).unwrap();

        let mut loaded = TestSession::load_from(id, tmp.path()).unwrap();
        let entry = loaded.usage_by_spec()["m"];
        assert_eq!(entry.cost, None, "no key means unpriced, not free");
        assert_eq!((entry.input, entry.output), (7, 3));

        let dir = tmp.path().join("rewritten");
        fs::create_dir(&dir).unwrap();
        loaded.save_to(&claim_for(&dir, &loaded), &dir).unwrap();
        assert!(
            saved_usage_by_spec(&dir, id)["m"].get("cost").is_none(),
            "an unpriced entry writes no cost key"
        );
    }

    /// What a turn billed is written verbatim, read back verbatim, and keeps
    /// adding up after a reload. A later unpriced turn must not throw away what
    /// the earlier ones paid.
    #[test]
    fn recorded_costs_survive_a_reload_and_keep_adding_up() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("anthropic/claude-sonnet-4", "/project");
        session.add_model_usage(
            "claude-sonnet-4",
            "anthropic",
            usage(100, Some(SONNET_COST)),
        );
        session.add_model_usage("claude-haiku-4", "anthropic", usage(30, None));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let on_disk = saved_usage_by_spec(dir, session.id);
        assert_eq!(
            on_disk["anthropic/claude-sonnet-4"]["cost"],
            Value::from(SONNET_COST)
        );

        let mut loaded = TestSession::load_from(session.id, dir).unwrap();
        loaded.add_model_usage("claude-sonnet-4", "anthropic", usage(50, None));
        loaded.add_model_usage("claude-haiku-4", "anthropic", usage(10, Some(HAIKU_COST)));

        let sonnet = loaded.usage_by_spec()["anthropic/claude-sonnet-4"];
        assert_eq!((sonnet.input, sonnet.cost), (150, Some(SONNET_COST)));
        let haiku = loaded.usage_by_spec()["anthropic/claude-haiku-4"];
        assert_eq!((haiku.input, haiku.cost), (40, Some(HAIKU_COST)));
    }

    #[test]
    fn usage_by_spec_absent_on_legacy_session() {
        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let json = format!(
            r#"{{"t":"header","v":2,"id":"{LEGACY_HEX_ID}","model":"m","cwd":"/","created_at":0}}
{{"t":"meta","title":"t","token_usage":null,"updated_at":0}}"#
        );
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(format!("{LEGACY_HEX_ID}.jsonl"));
        fs::write(&path, json).unwrap();
        let loaded = TestSession::load_from(id, tmp.path()).unwrap();
        assert!(loaded.usage_by_spec().is_empty());
    }

    /// A pre-spec session resumed under a provider: its bare rows gain that
    /// provider's prefix, even when the model id itself holds a slash - the
    /// legacy field name is the marker that the whole key is a bare id.
    #[test]
    fn legacy_bare_rows_gain_the_session_provider_on_load() {
        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let json = format!(
            r#"{{"t":"header","v":2,"id":"{LEGACY_HEX_ID}","model":"nvidia/openai/gpt-oss-120b","cwd":"/","created_at":0}}
{{"t":"meta","title":"t","token_usage":null,"updated_at":0,"usage_by_model":{{"openai/gpt-oss-120b":{{"input":7,"output":3}}}}}}"#
        );
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join(format!("{LEGACY_HEX_ID}.jsonl")), json).unwrap();

        let loaded = TestSession::load_from(id, tmp.path()).unwrap();
        let usage = &loaded.usage_by_spec()["nvidia/openai/gpt-oss-120b"];
        assert_eq!((usage.input, usage.output), (7, 3));
        assert_eq!(loaded.usage_by_spec().len(), 1);
    }

    /// The resumed session keeps spending on the same model: the re-keyed
    /// row and the new turns land in one row instead of splitting the
    /// model's spend across two.
    #[test]
    fn resumed_spending_merges_into_the_rekeyed_row() {
        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let json = format!(
            r#"{{"t":"header","v":2,"id":"{LEGACY_HEX_ID}","model":"anthropic/claude-sonnet-4","cwd":"/","created_at":0}}
{{"t":"meta","title":"t","token_usage":null,"updated_at":0,"usage_by_model":{{"claude-sonnet-4":{{"input":7,"output":3}}}}}}"#
        );
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join(format!("{LEGACY_HEX_ID}.jsonl")), json).unwrap();

        let mut loaded = TestSession::load_from(id, tmp.path()).unwrap();
        loaded.add_model_usage("claude-sonnet-4", "anthropic", usage(5, None));

        let rows = loaded.usage_by_spec();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows["anthropic/claude-sonnet-4"].input, 12);
    }

    /// `subagents` and `usage_by_model` moved off `SessionMeta` onto the
    /// session, which must not move them in the file: they were flattened into
    /// the meta record and they still sit there.
    #[test]
    fn session_owned_fields_keep_their_place_in_the_meta_record() {
        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let meta_line = concat!(
            r#"{"t":"meta","title":"t","token_usage":null,"updated_at":0,"fast":true,"#,
            r#""subagents":[{"tool_use_id":"t1","name":"child"}],"#,
            r#""usage_by_model":{"m":{"input":7,"output":3}}}"#,
        );
        let json = format!(
            r#"{{"t":"header","v":2,"id":"{LEGACY_HEX_ID}","model":"m","cwd":"/","created_at":0}}
{meta_line}"#
        );
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join(format!("{LEGACY_HEX_ID}.jsonl")), json).unwrap();

        let mut loaded = TestSession::load_from(id, tmp.path()).unwrap();
        assert_eq!(loaded.subagents()[0].name, "child");
        assert_eq!(loaded.usage_by_spec()["m"].total(), 10);
        assert!(loaded.meta.fast, "flattened meta still parses alongside");

        let dir = tmp.path().join("rewritten");
        fs::create_dir(&dir).unwrap();
        loaded.save_to(&claim_for(&dir, &loaded), &dir).unwrap();
        let reloaded = TestSession::load_from(id, &dir).unwrap();
        assert_same_session(&reloaded, &loaded);
        assert_eq!(reloaded.subagents(), loaded.subagents());
        assert_eq!(reloaded.usage_by_spec(), loaded.usage_by_spec());
    }

    /// A fork opens with the conversation it copied, in the directory that
    /// asked for it, owing nothing for the turns it did not run.
    #[test]
    fn fork_carries_the_transcript_and_none_of_the_spending() {
        const FORK_CWD: &str = "/project/fork";
        const TOOL_ID: &str = "tool-1";
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        session.insert_tool_output(TOOL_ID.into(), Arc::new(Value::from("out")));
        session.token_usage = Value::from(1_000);
        session.add_model_usage("m", "p", usage(1_000, Some(SONNET_COST)));
        let id = MakiId::generate();
        let tmp = TempDir::new().unwrap();

        let forked = session
            .fork(id, FORK_CWD, &StateDir::from_path(tmp.path().to_path_buf()))
            .unwrap();

        assert_eq!(forked.id, id);
        assert_eq!(forked.cwd, FORK_CWD);
        assert_eq!(forked.messages().len(), 1);
        assert!(forked.tool_outputs().contains_key(TOOL_ID));
        assert_eq!(forked.token_usage, Value::default());
        assert!(forked.usage_by_spec().is_empty());
    }

    /// A list of sessions tells the two apart. One without a name yet goes by its
    /// first prompt, and one without a prompt stays unnamed.
    #[test_case(Some("parser"), &["first"], &format!("{FORK_TITLE_PREFIX}parser") ; "named")]
    #[test_case(None, &["first"], &format!("{FORK_TITLE_PREFIX}first") ; "named_by_its_prompt")]
    #[test_case(None, &[], DEFAULT_TITLE ; "empty")]
    fn a_fork_says_so_in_its_title(title: Option<&str>, prompts: &[&str], expected: &str) {
        let tmp = TempDir::new().unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        for prompt in prompts {
            session.push_message(user_message(prompt));
        }
        if let Some(title) = title {
            session.set_title(title.into());
        }
        let storage = StateDir::from_path(tmp.path().to_path_buf());
        let forked = session.fork(MakiId::generate(), "/project", &storage);
        assert_eq!(forked.unwrap().title, expected);
    }

    /// A fork runs beside the original, so it leaves the queue and the draft to
    /// the original and plans in a file of its own, starting from the plan so far
    /// if there is one.
    #[test_case(Some(FORK_PLAN) ; "written_plan_is_copied")]
    #[test_case(None ; "unwritten_plan_gets_a_fresh_path")]
    fn fork_shares_neither_what_waits_nor_the_plan_file(plan: Option<&str>) {
        let tmp = TempDir::new().unwrap();
        let original_plan = tmp.path().join("original.md");
        if let Some(plan) = plan {
            fs::write(&original_plan, plan).unwrap();
        }
        let mut session: TestSession = Session::new("m", "/project");
        session.meta.queued_messages = vec![QUEUED_PROMPT.into()];
        session.meta.input_draft = Some(PENDING_DRAFT.into());
        session.meta.input_draft_writers = Some(StoredWriters::Agent);
        session.meta.plan_path = Some(original_plan.to_string_lossy().into_owned());

        let forked = session
            .fork(
                MakiId::generate(),
                "/project",
                &StateDir::from_path(tmp.path().to_path_buf()),
            )
            .unwrap();

        assert!(forked.meta.queued_messages.is_empty());
        assert_eq!(forked.meta.input_draft, None);
        assert_eq!(forked.meta.input_draft_writers, None);
        let fork_plan = PathBuf::from(forked.meta.plan_path.unwrap());
        assert_ne!(fork_plan, original_plan);
        assert_eq!(fs::read_to_string(&fork_plan).ok().as_deref(), plan);
    }

    #[test]
    fn roundtrip_jsonl_incremental() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));

        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.push_message(assistant_message("reply"));
        session.push_message(user_message("second"));
        session.tool_outputs.insert(
            "tool-1".into(),
            Arc::new(serde_json::json!({"result": "ok"})),
        );
        session
            .subagent_messages
            .insert("sub-1".into(), Arc::new(vec![user_message("sub-prompt")]));
        log.append(&claim_for(dir, &session), &session).unwrap();

        Arc::make_mut(session.subagent_messages.get_mut("sub-1").unwrap())
            .push(assistant_message("sub-reply"));
        session
            .subagent_messages
            .insert("sub-2".into(), Arc::new(vec![user_message("sub-2-prompt")]));
        log.append(&claim_for(dir, &session), &session).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 3);
        assert_eq!(loaded.tool_outputs().len(), 1);
        assert!(loaded.tool_outputs().contains_key("tool-1"));
        assert_eq!(loaded.subagent_messages["sub-1"].len(), 2);
        assert_eq!(loaded.subagent_messages["sub-2"].len(), 1);
    }

    /// The mirror re-adopts the run's snapshot on every checkpoint; that must
    /// not erase the void minted by a same-frame in-place replacement, or the
    /// writer appends onto a stale prefix and persists a mixed transcript.
    #[test]
    fn snapshot_adoption_does_not_erase_a_local_rewrite() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: Arc<TestSession> = Arc::new(Session::new("m", "/project"));
        let run = HistorySnapshot {
            epoch: next_epoch(),
            messages: Arc::new(vec![user_message("hi")]),
            frame: None,
            tools: None,
            title_source: None,
        };
        let meta = session.meta.clone();
        Session::checkpoint(
            &mut session,
            Some(&run),
            meta.clone(),
            Value::Null,
            no_tool_ids,
            Vec::new,
        );
        Arc::make_mut(&mut session).set_subagent_messages(
            "sub-1".into(),
            vec![user_message("old")],
            no_tool_ids,
        );
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        Arc::make_mut(&mut session).set_subagent_messages(
            "sub-1".into(),
            vec![user_message("new")],
            no_tool_ids,
        );
        let advanced = HistorySnapshot {
            epoch: run.epoch,
            messages: Arc::new(vec![user_message("hi"), assistant_message("reply")]),
            frame: None,
            tools: None,
            title_source: None,
        };
        Session::checkpoint(
            &mut session,
            Some(&advanced),
            meta,
            Value::Null,
            no_tool_ids,
            Vec::new,
        );
        write_through(&mut log, dir, &session);

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    fn frame_with_system(system: &str) -> StoredFrame {
        StoredFrame::new(
            system.into(),
            "hash".into(),
            Some(PromptFacts {
                date: "2026-10-02".into(),
                cwd: "/project".into(),
                model: "m".into(),
                instructions: " \n".into(),
                hints: BTreeMap::from([("memory/tags".into(), "rust, cache".into())]),
            }),
            Vec::new(),
        )
    }

    /// The agent sets a frame, or grows it with late MCP tools, without adding
    /// a message. That snapshot still has to reach disk, or a resumed session
    /// sends tools its thinking was never signed under. A frame that stayed
    /// the same is not written again when the next message comes.
    #[test]
    fn frame_only_snapshots_are_checkpointed_and_appended() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut produced = HistorySnapshot::new(vec![user_message("hi")]);
        let mut session: Arc<TestSession> = Arc::new(Session::new("m", "/project"));
        let meta = session.meta.clone();
        Session::checkpoint(
            &mut session,
            Some(&produced),
            meta.clone(),
            Value::Null,
            no_tool_ids,
            Vec::new,
        );
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        let mut frame = frame_with_system(FRAME_SYSTEM);
        for name in LATE_MCP_TOOLS {
            frame
                .mcp_tools
                .push(json!({"name": name, "input_schema": {"type": "object"}}));
            produced.frame = Some(Arc::new(frame.clone()));
            Session::checkpoint(
                &mut session,
                Some(&produced),
                meta.clone(),
                Value::Null,
                no_tool_ids,
                Vec::new,
            );
            log.append(&claim_for(dir, &session), &session).unwrap();
        }
        produced.messages = Arc::new(vec![user_message("hi"), assistant_message("reply")]);
        Session::checkpoint(
            &mut session,
            Some(&produced),
            meta,
            Value::Null,
            no_tool_ids,
            Vec::new,
        );
        log.append(&claim_for(dir, &session), &session).unwrap();

        let raw = fs::read_to_string(jsonl_path(dir, session.id)).unwrap();
        assert_eq!(raw.matches(FRAME_TAG).count(), LATE_MCP_TOOLS.len());
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    /// Compaction drops the frame and may set the next one before the writer
    /// runs. An append cannot erase a frame record, so the log must never let
    /// the old one win on load.
    #[test_case(None ; "dropped_loads_none")]
    #[test_case(Some(NEXT_FRAME_SYSTEM) ; "replaced_after_a_drop_loads_the_new_one")]
    fn a_dropped_frame_is_never_resurrected_by_the_log(next_system: Option<&str>) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.set_frame(Some(Arc::new(frame_with_system(FRAME_SYSTEM))));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.set_frame(None);
        let next = next_system.map(|system| Arc::new(frame_with_system(system)));
        session.set_frame(next.clone());
        write_through(&mut log, dir, &session);
        session.push_message(assistant_message("reply"));
        write_through(&mut log, dir, &session);

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.frame(), next.as_ref());
        assert_same_session(&loaded, &session);
    }

    #[test]
    fn replacing_subagent_messages_rewrites_the_log() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.set_subagent_messages("sub-1".into(), vec![user_message("old")], no_tool_ids);
        write_through(&mut log, dir, &session);

        session.set_subagent_messages("sub-1".into(), vec![user_message("new")], no_tool_ids);
        write_through(&mut log, dir, &session);

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    /// The whole transcript comes back after every prompt of a plugin task.
    /// One that only grew appends its tail; one handed over unchanged is not
    /// even a write.
    #[test]
    fn extending_subagent_messages_appends_to_the_log() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();
        session.set_subagent_messages("sub-1".into(), vec![user_message("first")], no_tool_ids);
        write_through(&mut log, dir, &session);
        let (rewrites, revision) = (session.rewrites, session.revision);

        session.set_subagent_messages("sub-1".into(), vec![user_message("first")], no_tool_ids);
        assert_eq!(session.revision, revision);

        session.set_subagent_messages(
            "sub-1".into(),
            vec![user_message("first"), assistant_message("reply")],
            no_tool_ids,
        );
        assert_eq!(session.rewrites, rewrites);
        assert!(session.revision > revision);
        log.append(&claim_for(dir, &session), &session).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.subagent_messages["sub-1"].len(), 2);
        assert_same_session(&loaded, &session);
    }

    #[test]
    fn log_asks_for_a_rewrite_once_appends_pile_up() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        for i in 0..MAX_APPENDS {
            session.push_message(user_message(&format!("m{i}")));
            log.append(&claim_for(dir, &session), &session).unwrap();
        }
        session.push_message(user_message("one too many"));

        assert!(matches!(
            log.append(&claim_for(dir, &session), &session),
            Err(SessionError::LogDiverged {
                reason: LOG_BLOATED
            })
        ));
    }

    /// `cwd` and `model` live in the header record, so changing them must
    /// diverge the log into a rewrite, which also refreshes the cwd index.
    #[test]
    fn cwd_and_model_changes_survive_reload_through_a_rewrite() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/old");
        session.push_message(user_message("hi"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.set_model("m2".into());
        session.set_cwd("/new".into());
        assert!(matches!(
            log.append(&claim_for(dir, &session), &session),
            Err(SessionError::LogDiverged { .. })
        ));
        drop(SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap());

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.model, "m2");
        assert_eq!(loaded.cwd, "/new");
        assert_eq!(
            load_cwd_index(dir).get("/new"),
            Some(&session.id.to_string())
        );
    }

    /// The window rides the `meta` record, which appends carry, so it needs
    /// no rewrite and no cursor reset.
    #[test]
    fn context_window_changes_append() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/cwd");
        session.push_message(user_message("hi"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.set_meta(SessionMeta {
            context_window: Some(50_000),
            ..SessionMeta::default()
        });
        log.append(&claim_for(dir, &session), &session)
            .expect("a meta change appends");
        assert_eq!(
            TestSession::load_from(session.id, dir)
                .unwrap()
                .meta
                .context_window,
            Some(50_000)
        );

        session.set_meta(SessionMeta::default());
        log.append(&claim_for(dir, &session), &session)
            .expect("lifting the cap appends too");
        assert_eq!(
            TestSession::load_from(session.id, dir)
                .unwrap()
                .meta
                .context_window,
            None
        );
    }

    #[test]
    fn append_wrong_session_returns_id_mismatch() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let session_a: TestSession = Session::new("m", "/project");
        let session_b: TestSession = Session::new("m", "/project");
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session_a), &session_a).unwrap();

        let err = log
            .append(&claim_for(dir, &session_b), &session_b)
            .unwrap_err();
        assert!(matches!(err, SessionError::IdMismatch { .. }));
    }

    #[test]
    fn crash_recovery_truncated_line() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("survives"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let path = jsonl_path(dir, session.id);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"t\":\"msg\",\"d\":{\"trun").unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 1);
    }

    #[test]
    fn rewind_compact() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        for i in 0..10 {
            session.push_message(user_message(&format!("msg-{i}")));
        }
        session.set_subagent_messages(
            "sub-1".into(),
            vec![user_message("sub-prompt"), assistant_message("sub-reply")],
            no_tool_ids,
        );
        drop(SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap());

        session.truncate_messages(5);
        session.tool_outputs.clear();
        session.subagent_messages.remove("sub-1");
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.push_message(user_message("after-compact-1"));
        session.push_message(user_message("after-compact-2"));
        session.push_message(user_message("after-compact-3"));
        log.append(&claim_for(dir, &session), &session).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 8);
        assert!(loaded.subagent_messages().is_empty());
    }

    fn archive_dir_for(dir: &Path, id: MakiId) -> PathBuf {
        dir.join(ARCHIVE_DIR).join(id.to_string())
    }

    fn archive_paths(dir: &Path, id: MakiId) -> Vec<PathBuf> {
        let mut paths = fs::read_dir(archive_dir_for(dir, id))
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| is_jsonl(path))
            .collect::<Vec<_>>();
        paths.sort();
        paths
    }

    fn msg_line_count(path: &Path) -> usize {
        fs::read(path)
            .unwrap()
            .split(|&b| b == b'\n')
            .filter(|line| line.starts_with(MSG_PREFIX))
            .count()
    }

    #[test]
    fn rewrite_dropping_messages_archives_the_old_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        for i in 0..5 {
            session.push_message(user_message(&format!("turn {i}")));
        }
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        session.replace_messages(vec![user_message("summary")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let live = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(live.messages().len(), 1);
        let archives = archive_paths(dir, session.id);
        assert_eq!(archives.len(), 1);
        assert_eq!(msg_line_count(&archives[0]), 5);
    }

    #[test]
    fn rewrite_without_shrink_does_not_archive() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        session.push_message(user_message("two"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert!(!archive_dir_for(dir, session.id).exists());
    }

    /// A summary pair can replace two turns and keep the count. That still
    /// parks the old log, but only once: a later run with the same head must
    /// not, even at the same count.
    #[test]
    fn compaction_keeping_the_count_archives_once() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: Arc<TestSession> = Arc::new(Session::new("m", "/project"));
        let claim = claim_for(dir, &session);
        let adopt = |session: &mut Arc<TestSession>, messages: Vec<Value>| {
            let snapshot = HistorySnapshot::new(messages);
            let meta = session.meta.clone();
            Session::checkpoint(
                session,
                Some(&snapshot),
                meta,
                Value::Null,
                no_tool_ids,
                Vec::new,
            );
            claim.persist(&**session).unwrap();
        };
        let turns = vec![user_message("one huge prompt"), assistant_message("reply")];
        let compacted = vec![user_message("so far?"), assistant_message("summary")];

        adopt(&mut session, turns.clone());
        adopt(&mut session, compacted.clone());
        adopt(&mut session, compacted);

        let windows = TestSession::archive_windows_in(session.id, dir);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].sealed_by, SealedBy::Compaction);
        let archived = TestSession::archive_in(session.id, windows[0].seq, dir)
            .unwrap()
            .unwrap();
        assert_eq!(archived.messages(), turns.as_slice());
    }

    /// The new turns can take the place of the old ones before anything is
    /// written, and then neither the count nor the head tells.
    #[test_case(false ; "of_a_session_written_here")]
    #[test_case(true ; "of_a_session_just_loaded")]
    fn a_cut_filled_up_again_archives_once(is_loaded: bool) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        let mut claim = claim_for(dir, &session);
        for text in ["kept", "dropped"] {
            session.push_message(user_message(text));
        }
        claim.persist(&session).unwrap();
        if is_loaded {
            drop(claim);
            (session, claim) = TestSession::claim_and_load_from(session.id, dir).unwrap();
        }

        session.truncate_messages(1);
        for text in ["instead", "after that"] {
            session.push_message(user_message(text));
            claim.persist(&session).unwrap();
        }

        let windows = TestSession::archive_windows_in(session.id, dir);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].sealed_by, SealedBy::Rewind);
    }

    fn compacted(mut summary: Value, turns: &[&str]) -> Vec<Value> {
        summary["compaction"] = json!({"len": 2});
        let turns = turns.iter().map(|text| user_message(text));
        [user_message("so far?"), summary]
            .into_iter()
            .chain(turns)
            .collect()
    }

    /// Both compactions kept the same tail, so they start with the same
    /// question and no turn is missing. Only the summary went.
    #[test_case(&["kept"] ; "same_count")]
    #[test_case(&["kept", "newer"] ; "grown")]
    fn a_summary_replaced_over_the_same_tail_is_archived(turns: &[&str]) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let first = compacted(assistant_message("first summary"), &["kept"]);
        let mut session: TestSession = Session::new("model", "/p");
        let claim = claim_for(dir, &session);
        session.replace_messages(first.clone());
        claim.persist(&session).unwrap();

        session.replace_messages(compacted(assistant_message("second summary"), turns));
        claim.persist(&session).unwrap();

        let windows = TestSession::archive_windows_in(session.id, dir);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].sealed_by, SealedBy::Compaction);
        let archived = TestSession::archive_in(session.id, windows[0].seq, dir)
            .unwrap()
            .unwrap();
        assert_eq!(archived.messages(), first);
    }

    /// The host takes thinking out of old messages in place, a compaction's
    /// own included, and that drops no turn.
    #[test]
    fn thinking_gone_from_a_summary_does_not_archive() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let summary = assistant_message("summary");
        let mut thought = summary.clone();
        let thinking = json!({"type": "thinking", "thinking": "hm"});
        thought["content"]
            .as_array_mut()
            .unwrap()
            .insert(0, thinking);
        let mut session: TestSession = Session::new("model", "/p");
        session.replace_messages(compacted(thought, &["kept"]));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        session.replace_messages(compacted(summary, &["kept"]));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert_eq!(session.sealed_by, SealedBy::Unknown);
        assert!(!archive_dir_for(dir, session.id).exists());
    }

    /// An older build may have written the same head in other bytes. Every
    /// headless process starts with a rewrite, so that must not park the log.
    #[test]
    fn head_in_other_bytes_does_not_archive() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let path = jsonl_path(dir, session.id);
        let log = fs::read_to_string(&path).unwrap();
        let respelled = log.replacen(r#""one""#, r#""\u006fne""#, 1);
        assert_ne!(respelled, log);
        fs::write(&path, respelled).unwrap();

        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert!(!archive_dir_for(dir, session.id).exists());
    }

    /// A session stored before message ids is named at open, so its first
    /// write carries a head that differs from the stored one only in its id.
    #[test]
    fn head_named_after_it_was_stored_does_not_archive() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let mut named = user_message("one");
        named[MESSAGE_ID_FIELD] = format!("{}-0", session.id).into();
        session.replace_messages(vec![named]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert!(!archive_dir_for(dir, session.id).exists());
    }

    fn stored_task(id: &str, plugin: Option<&str>, parent_call: Option<&str>) -> StoredSubagent {
        StoredSubagent {
            tool_use_id: id.into(),
            name: "sub".into(),
            model: None,
            thinking: None,
            fast: false,
            plugin: plugin.map(Arc::from),
            parent_call: parent_call.map(str::to_owned),
            cost: None,
            started_at: None,
            ended_at: None,
            error: None,
        }
    }

    /// A session of an older build with work beside its chat: a finished plugin
    /// task, and a nested one from before the owner was stored.
    fn session_with_work_beside(turns: Vec<Value>) -> TestSession {
        let mut session: TestSession = Session::new("model", "/p");
        session.replace_messages(turns);
        for task in BESIDE {
            let tool = format!("{task}-tool");
            session.set_subagent_messages(task.into(), vec![tool.as_str().into()], said_ids);
            session.insert_tool_output(tool, Arc::new(Value::Null));
            session.insert_tool_output(task.into(), Arc::new(Value::Null));
        }
        session.set_subagents(vec![
            stored_task(BESIDE[0], Some("ci"), None),
            stored_task(BESIDE[1], None, None),
        ]);
        session
    }

    fn assert_work_beside_is_there(session: &TestSession) {
        for task in BESIDE {
            let tool = format!("{task}-tool");
            let found = [
                session.subagent_messages().contains_key(task),
                session.subagents().iter().any(|sa| sa.tool_use_id == task),
                session.tool_outputs().contains_key(task),
                session.tool_outputs().contains_key(&tool),
            ];
            assert_eq!(found, [true; 4], "{task}");
        }
    }

    /// The first checkpoint after an open brings the names the open gave, and
    /// nothing is parked for it, so a prune there would lose state for good.
    #[test]
    fn naming_the_head_prunes_nothing() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let turns = vec![user_message("one"), assistant_message("reply")];
        let mut stored = session_with_work_beside(turns);
        stored.save_to(&claim_for(dir, &stored), dir).unwrap();

        let mut session = Arc::new(TestSession::load_from(stored.id, dir).unwrap());
        let mut named = session.messages().to_vec();
        for (index, message) in named.iter_mut().enumerate() {
            message[MESSAGE_ID_FIELD] = format!("{}-{index}", stored.id).into();
        }
        let (snapshot, meta) = (HistorySnapshot::new(named), session.meta.clone());
        Session::checkpoint(
            &mut session,
            Some(&snapshot),
            meta,
            Value::Null,
            said_ids,
            Vec::new,
        );
        let mut session = Arc::unwrap_or_clone(session);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert!(!archive_dir_for(dir, session.id).exists());
        assert_work_beside_is_there(&session);
        assert_work_beside_is_there(&TestSession::load_from(session.id, dir).unwrap());
    }

    /// A repair drops a result no call asked for, here the head itself, and
    /// that is no compaction. The dropped message is still parked.
    #[test]
    fn a_repaired_open_prunes_nothing() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let turns = vec![user_message("orphan"), user_message("one")];
        let mut stored = session_with_work_beside(turns);
        stored.save_to(&claim_for(dir, &stored), dir).unwrap();

        let mut session = Arc::new(TestSession::load_from(stored.id, dir).unwrap());
        let opened = HistorySnapshot::new(vec![user_message("one")]);
        Session::adopt_opened(&mut session, &opened);
        let revision = session.revision();
        let meta = session.meta.clone();
        Session::checkpoint(
            &mut session,
            Some(&opened),
            meta,
            Value::Null,
            said_ids,
            || panic!("{NO_COMPACTION}"),
        );
        let mut session = Arc::unwrap_or_clone(session);
        assert_eq!(session.revision(), revision);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert_eq!(archive_paths(dir, session.id).len(), 1);
        assert_work_beside_is_there(&TestSession::load_from(session.id, dir).unwrap());
    }

    /// Two compactions that keep the same tail ask the same question, stamped
    /// with the time the tail starts at, and write as many messages. Only the
    /// id of the question tells that the first summary is gone. An older build
    /// stored none, and then the name it got at open does.
    #[test_case(true ; "under_the_id_it_was_stored_with")]
    #[test_case(false ; "named_as_it_opened")]
    fn a_summary_of_a_summary_archives_the_first(has_ids: bool) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let summarized = |nth: usize, has_ids: bool| {
            let mut question = user_message("question");
            if has_ids {
                question[MESSAGE_ID_FIELD] = format!("question-{nth}").into();
            }
            let summary = assistant_message(&format!("summary-{nth}"));
            vec![question, summary, user_message("the kept tail")]
        };
        let first = summarized(0, has_ids);
        let mut stored: TestSession = Session::new("model", "/p");
        stored.replace_messages(first.clone());
        stored.save_to(&claim_for(dir, &stored), dir).unwrap();

        let (session, claim) = TestSession::claim_and_load_from(stored.id, dir).unwrap();
        let mut session = Arc::new(session);
        Session::adopt_opened(&mut session, &HistorySnapshot::new(summarized(0, true)));
        let meta = session.meta.clone();
        Session::checkpoint(
            &mut session,
            Some(&HistorySnapshot::new(summarized(1, true))),
            meta,
            Value::Null,
            said_ids,
            Vec::new,
        );
        claim.persist(&session).unwrap();

        assert_eq!(archive_paths(dir, session.id).len(), 1);
        let archived = TestSession::archive_in(session.id, 1, dir).unwrap();
        assert_eq!(archived.unwrap().messages(), first);
    }

    #[test]
    fn archived_file_round_trips() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        let pre: Vec<Value> = (0..3).map(|i| user_message(&format!("turn {i}"))).collect();
        for msg in &pre {
            session.push_message(msg.clone());
        }
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        session.replace_messages(vec![assistant_message("summary")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let scratch = TempDir::new().unwrap();
        let archives = archive_paths(dir, session.id);
        assert_eq!(archives.len(), 1);
        fs::copy(
            &archives[0],
            scratch.path().join(format!("{}.jsonl", session.id)),
        )
        .unwrap();
        let archived = TestSession::load_from(session.id, scratch.path()).unwrap();
        assert_eq!(archived.messages(), pre.as_slice());
    }

    /// Nothing prunes an archive any more, so every shrink rewrite leaves its
    /// file behind: five rounds, five archives, oldest first by seq.
    #[test]
    fn archives_accumulate_across_rewrites() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("seed"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        for round in 1..=5 {
            for _ in 0..round {
                session.push_message(user_message(&format!("turn {round}")));
            }
            session.save_to(&claim_for(dir, &session), dir).unwrap();
            session.replace_messages(vec![user_message(&format!("summary {round}"))]);
            session.save_to(&claim_for(dir, &session), dir).unwrap();
        }

        let archives = archive_paths(dir, session.id);
        assert_eq!(archives.len(), 5);
        let mut msg_counts: Vec<usize> = archives.iter().map(|p| msg_line_count(p)).collect();
        msg_counts.sort_unstable();
        assert_eq!(msg_counts, [2, 3, 4, 5, 6]);
    }

    /// A new name has to beat every name already there, or a fresh archive
    /// would land on an old one and lose the turns it holds.
    #[test]
    fn archive_names_count_up_from_the_newest() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.push_message(user_message("two"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let archive_dir = archive_dir_for(dir, session.id);
        fs::create_dir_all(&archive_dir).unwrap();
        let existing = archive_dir.join(format!("{EXISTING_ARCHIVE_SEQ}.jsonl"));
        fs::write(&existing, "").unwrap();

        session.replace_messages(vec![user_message("summary")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let fresh = archive_dir.join(format!("{}.jsonl", EXISTING_ARCHIVE_SEQ + 1));
        assert_eq!(
            archive_paths(dir, session.id),
            vec![existing, fresh.clone()]
        );
        assert_eq!(msg_line_count(&fresh), 2);
    }

    #[test]
    fn delete_removes_legacy_task_logs_of_that_session_only() {
        let tmp = TempDir::new().unwrap();
        let state = StateDir::from_path(tmp.path().to_path_buf());
        let sessions_dir = state.ensure_subdir(SESSIONS_DIR).unwrap();
        let mut doomed: TestSession = Session::new("model", "/p");
        let mut kept: TestSession = Session::new("model", "/p");
        for session in [&mut doomed, &mut kept] {
            session
                .save_to(&claim_for(&sessions_dir, session), &sessions_dir)
                .unwrap();
            let logs = session_task_logs_dir(tmp.path(), session.id);
            fs::create_dir_all(&logs).unwrap();
            fs::write(logs.join("call.log"), "output").unwrap();
        }

        TestSession::delete(&claim_id(&sessions_dir, doomed.id), &state).unwrap();

        assert!(!session_task_logs_dir(tmp.path(), doomed.id).exists());
        assert!(
            session_task_logs_dir(tmp.path(), kept.id)
                .join("call.log")
                .exists()
        );
    }

    #[test]
    fn delete_removes_archive_dir() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.push_message(user_message("two"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        session.replace_messages(vec![user_message("summary")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let archive_dir = archive_dir_for(dir, session.id);
        assert!(archive_dir.exists());

        TestSession::delete_from(&claim_id(dir, session.id), dir).unwrap();
        assert!(!archive_dir.exists());
        assert!(!jsonl_path(dir, session.id).exists());
    }

    #[test]
    fn delete_removes_data_dir_of_that_session_only() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let data_dir = dir.join(DATA_DIR).join(session.id.to_string());
        let foreign = dir.join(DATA_DIR).join("other-session");
        for keyed in [&data_dir, &foreign] {
            fs::create_dir_all(keyed.join("notes")).unwrap();
            fs::write(keyed.join("notes/scratch.md"), "a note").unwrap();
        }

        TestSession::delete_from(&claim_id(dir, session.id), dir).unwrap();
        assert!(!data_dir.exists());
        assert!(foreign.join("notes/scratch.md").exists());
    }

    #[test]
    fn archives_list_windows_oldest_first_with_what_sealed_them() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.push_message(user_message("two"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        // Shrink rewrite parks the full log under archive/1/.
        session.replace_messages(vec![user_message("summary")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        session.push_message(user_message("later"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        // A rewind parks the second window under archive/2/.
        session.truncate_messages(1);
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        // A file that is not a window still lists by name; reading it fails
        // without hiding the ones that parse.
        fs::write(
            archive_dir_for(dir, session.id).join("3.jsonl"),
            "CORRUPT\n",
        )
        .unwrap();

        let windows = TestSession::archive_windows_in(session.id, dir);
        let seqs: Vec<u64> = windows.iter().map(|window| window.seq).collect();
        assert_eq!(seqs, [1, 2, 3]);
        assert_eq!(windows[0].sealed_by, SealedBy::Compaction);
        assert_eq!(windows[1].sealed_by, SealedBy::Rewind);

        let first = TestSession::archive_in(session.id, 1, dir)
            .unwrap()
            .unwrap();
        assert_eq!(first.messages().len(), 2);
        let second = TestSession::archive_in(session.id, 2, dir)
            .unwrap()
            .unwrap();
        assert_eq!(second.messages().len(), 2);
        assert!(
            TestSession::archive_in(session.id, 9, dir)
                .unwrap()
                .is_none()
        );
        assert!(TestSession::archive_in(session.id, 3, dir).is_err());
    }

    #[test]
    fn archive_windows_lists_metadata_without_parsing_messages() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.push_message(user_message("two"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        session.replace_messages(vec![user_message("summary")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let windows = TestSession::archive_windows_in(session.id, dir);
        assert_eq!(
            windows,
            [ArchiveWindow {
                seq: 1,
                sealed_at: session.updated_at,
                sealed_by: SealedBy::Compaction,
            }]
        );
    }

    /// An archive written before the sidecar existed still lists, with the
    /// closest seal time its file still carries.
    #[test]
    fn an_archive_without_a_sidecar_answers_unknown() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.push_message(user_message("one"));
        session.push_message(user_message("two"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        session.replace_messages(vec![user_message("summary")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        fs::remove_file(archive_dir_for(dir, session.id).join("1.meta")).unwrap();

        let windows = TestSession::archive_windows_in(session.id, dir);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].sealed_by, SealedBy::Unknown);
        assert_ne!(windows[0].sealed_at, 0);
    }

    #[test]
    fn started_at_reads_the_header_alone() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("model", "/p");
        session.created_at = 42;
        session.push_message(user_message("one"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert_eq!(TestSession::started_at_in(session.id, dir), Some(42));
        assert_eq!(TestSession::started_at_in(MakiId::generate(), dir), None);
    }

    /// A rename with no new messages must survive restart, while a no-op
    /// append must not grow the file.
    #[test]
    fn append_writes_meta_only_when_it_changed() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        let path = jsonl_path(dir, session.id);
        let size_before = fs::metadata(&path).unwrap().len();
        log.append(&claim_for(dir, &session), &session).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), size_before);

        session.title = "renamed".into();
        session.updated_at = 42;
        log.append(&claim_for(dir, &session), &session).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.title, "renamed");
        assert_eq!(loaded.updated_at, 42);
    }

    #[test]
    fn load_nonexistent_returns_not_found() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let err = TestSession::load_from(id, tmp.path()).unwrap_err();
        assert!(matches!(
            err,
            SessionError::Storage(StorageError::NotFound(_))
        ));
    }

    #[test_case("550e8400-e29b-41d4-a716-446655440000")]
    #[test_case("550e8400e29b41d4a716446655440000")]
    fn load_legacy_hex_filename_migrates_to_canonical(legacy: &str) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        let id: MakiId = legacy.parse().unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        session.id = id;
        session.push_message(user_message("legacy"));
        let legacy_path = dir.join(format!("{legacy}.jsonl"));
        write_legacy_jsonl(&legacy_path, &session);

        let loaded = TestSession::load_from(id, dir).unwrap();
        assert_eq!(loaded.id, id);
        assert_eq!(loaded.messages().len(), 1);

        assert!(!legacy_path.exists());
        let canonical = jsonl_path(dir, id);
        assert!(canonical.exists());
    }

    #[test]
    fn list_filters_by_cwd() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut s1: TestSession = Session::new("m", "/project-a");
        let mut s2: TestSession = Session::new("m", "/project-b");
        let mut s3: TestSession = Session::new("m", "/project-a");
        s1.save_to(&claim_for(dir, &s1), dir).unwrap();
        s2.save_to(&claim_for(dir, &s2), dir).unwrap();
        s3.save_to(&claim_for(dir, &s3), dir).unwrap();

        let list = TestSession::list_in("/project-a", dir).unwrap();
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|s| s.id != s2.id && s.cwd == "/project-a"));
    }

    #[test]
    fn list_all_spans_cwds_newest_first() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        // `SessionLog::rewrite` persists `updated_at` verbatim; `save_to`
        // would stamp both sessions with the same wall-clock second.
        let mut older: TestSession = Session::new("m", "/project-a");
        older.updated_at = 100;
        SessionLog::rewrite(dir, &claim_for(dir, &older), &older).unwrap();
        let mut newer: TestSession = Session::new("m", "/project-b");
        newer.updated_at = 200;
        SessionLog::rewrite(dir, &claim_for(dir, &newer), &newer).unwrap();

        let list = TestSession::list_all_in(dir).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, newer.id);
        assert_eq!(list[0].cwd, "/project-b");
        assert_eq!(list[1].id, older.id);
        assert_eq!(list[1].cwd, "/project-a");
    }

    /// Rewrites the scan-cache title of `id` without touching the session
    /// file, so a later list showing [`TAMPERED_TITLE`] proves it was served
    /// from the cache instead of re-reading the file.
    fn tamper_cached_title(dir: &Path, id: MakiId) {
        let cache_path = dir.join(SCAN_CACHE_FILE);
        let mut cache: Value = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
        let entry = cache
            .as_object_mut()
            .unwrap()
            .get_mut(&format!("{id}.jsonl"))
            .expect("session missing from scan cache");
        entry["header"]["title"] = TAMPERED_TITLE.into();
        fs::write(&cache_path, serde_json::to_vec(&cache).unwrap()).unwrap();
    }

    /// One scan must cache headers of every cwd, so reopening the picker
    /// here or in another project never re-reads unchanged files.
    #[test]
    fn list_serves_all_cwds_from_cache_after_one_scan() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut a: TestSession = Session::new("m", "/project-a");
        a.save_to(&claim_for(dir, &a), dir).unwrap();
        let mut b: TestSession = Session::new("m", "/project-b");
        b.save_to(&claim_for(dir, &b), dir).unwrap();
        TestSession::list_in("/project-a", dir).unwrap();

        tamper_cached_title(dir, a.id);
        tamper_cached_title(dir, b.id);
        let list_a = TestSession::list_in("/project-a", dir).unwrap();
        assert_eq!(list_a[0].title, TAMPERED_TITLE);
        let list_b = TestSession::list_in("/project-b", dir).unwrap();
        assert_eq!(list_b[0].title, TAMPERED_TITLE);
    }

    #[test]
    fn list_rescans_changed_file_and_prunes_deleted() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut s1: TestSession = Session::new("m", "/project");
        s1.push_message(user_message("hi"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &s1), &s1).unwrap();
        let s2: TestSession = Session::new("m", "/project");
        SessionLog::rewrite(dir, &claim_for(dir, &s2), &s2).unwrap();
        TestSession::list_in("/project", dir).unwrap();

        s1.title = "renamed".into();
        log.append(&claim_for(dir, &s1), &s1).unwrap();
        TestSession::delete_from(&claim_id(dir, s2.id), dir).unwrap();

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "renamed");
        let cache: Value =
            serde_json::from_slice(&fs::read(dir.join(SCAN_CACHE_FILE)).unwrap()).unwrap();
        assert_eq!(cache.as_object().unwrap().len(), 1, "deleted entry pruned");
    }

    #[test]
    fn dirty_persisted_title_normalized_on_list_and_load() {
        const NORMALIZED: &str = "line one line two";
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut s: TestSession = Session::new("m", "/project");
        s.push_message(user_message("hi"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &s), &s).unwrap();
        s.title = "line one\n\n\tline two".into();
        log.append(&claim_for(dir, &s), &s).unwrap();

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(list[0].title, NORMALIZED);
        assert_eq!(TestSession::load_from(s.id, dir).unwrap().title, NORMALIZED);
    }

    #[test_case(Some(b"{ not json".as_slice()) ; "corrupt_cache")]
    #[test_case(None ; "missing_cache")]
    fn list_survives_bad_scan_cache(content: Option<&[u8]>) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut s: TestSession = Session::new("m", "/project");
        s.save_to(&claim_for(dir, &s), dir).unwrap();
        if let Some(content) = content {
            fs::write(dir.join(SCAN_CACHE_FILE), content).unwrap();
        }

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, s.id);
    }

    fn save_with_time(session: &mut TestSession, dir: &Path, time: u64) {
        session.updated_at = time;
        SessionLog::rewrite(dir, &claim_for(dir, session), session).unwrap();
        update_cwd_index(dir, &session.cwd, session.id).unwrap();
    }

    #[test]
    fn latest_returns_most_recent_for_cwd() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut s1: TestSession = Session::new("m", "/project");
        s1.title = "first".into();
        save_with_time(&mut s1, dir, 1000);

        let mut s2: TestSession = Session::new("m", "/other");
        save_with_time(&mut s2, dir, 2000);

        let mut s3: TestSession = Session::new("m", "/project");
        s3.title = "latest".into();
        save_with_time(&mut s3, dir, 3000);

        let latest = TestSession::claim_latest_in("/project", dir)
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(latest.title, "latest");
    }

    #[test]
    fn latest_falls_back_when_index_stale() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let index_path = dir.join(CWD_INDEX_FILE);
        let stale: HashMap<String, String> = [("/project".into(), "deleted-id".into())].into();
        fs::write(&index_path, serde_json::to_vec(&stale).unwrap()).unwrap();

        let latest = TestSession::claim_latest_in("/project", dir)
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(latest.id, session.id);
    }

    #[test_case("short title", "short title" ; "short_passthrough")]
    #[test_case("", DEFAULT_TITLE ; "empty_defaults")]
    #[test_case(
        "This is a very long title that exceeds the sixty character limit and should be truncated at a word boundary",
        "This is a very long title that exceeds the sixty character…"
        ; "long_truncates_at_word"
    )]
    #[test_case("one\n\ntwo\t three", "one two three" ; "whitespace_collapses")]
    #[test_case("a\u{1b}]52;c;eA==\u{7}b\u{9b}c", "a ]52;c;eA== b c" ; "control_characters_never_reach_a_terminal")]
    #[test_case("\u{202e}\u{200b}\u{fe0f}", DEFAULT_TITLE ; "marks_nobody_sees_defaults")]
    fn title_extraction(input: &str, expected: &str) {
        let messages: Vec<Value> = if input.is_empty() {
            vec![]
        } else {
            vec![user_message(input)]
        };
        assert_eq!(generate_title(&messages), expected);
    }

    #[test_case("a\u{202e}cod.exe\u{202c}", "acod.exe" ; "an_override_turns_nothing_around")]
    #[test_case("a\u{2067}b\u{2069} \u{200f}c\u{61c}", "ab c" ; "isolates_and_direction_marks")]
    #[test_case("\u{feff}a\u{200b}b\u{ad}c", "abc" ; "zero_width_characters")]
    #[test_case("\u{200d}a\u{200d} \u{200c}b \u{200d}\u{200d}", "a b" ; "joiners_that_join_nothing")]
    #[test_case("a \u{fe0f}\u{fe0f}", "a" ; "a_selector_behind_nothing")]
    #[test_case("\u{202e} \u{200b}\u{200d}\u{e0067}", "" ; "nothing_but_marks")]
    #[test_case("👩\u{200d}💻 ❤\u{fe0f}\u{200d}🔥", "👩\u{200d}💻 ❤\u{fe0f}\u{200d}🔥" ; "joined_emoji_stay")]
    #[test_case("🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}", "🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}" ; "a_flag_of_tags_stays")]
    #[test_case("می\u{200c}خواهم", "می\u{200c}خواهم" ; "a_persian_word_stays")]
    fn a_title_keeps_only_the_marks_that_draw_something(raw: &str, expected: &str) {
        assert_eq!(normalize_title(raw), expected);
    }

    /// Forks, rewinds and restores carry no typed text, so they name the
    /// session after the first message as it stands.
    #[test_case(Some(TYPED_PROMPT), TYPED_PROMPT ; "typed_text_names_it_over_the_rewrite")]
    #[test_case(None, REWRITTEN_PROMPT ; "without_typed_text_the_message_names_it")]
    fn checkpoint_titles_from_the_typed_text_first(typed: Option<&str>, expected: &str) {
        let mut session: Arc<TestSession> = Arc::new(Session::new("m", "/project"));
        let mut snapshot = HistorySnapshot::new(vec![user_message(REWRITTEN_PROMPT)]);
        snapshot.title_source = typed.map(Arc::from);
        let meta = session.meta.clone();
        Session::checkpoint(
            &mut session,
            Some(&snapshot),
            meta,
            Value::Null,
            no_tool_ids,
            Vec::new,
        );
        assert_eq!(session.title, expected);
    }

    #[test]
    fn delete_removes_file_and_cwd_index() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut s1: TestSession = Session::new("m", "/project");
        s1.save_to(&claim_for(dir, &s1), dir).unwrap();
        let mut s2: TestSession = Session::new("m", "/other");
        s2.save_to(&claim_for(dir, &s2), dir).unwrap();

        TestSession::delete_from(&claim_id(dir, s1.id), dir).unwrap();
        assert!(!jsonl_path(dir, s1.id).exists());
        let index = load_cwd_index(dir);
        assert!(!index.values().any(|v| *v == s1.id.to_string()));
        assert_eq!(index.get("/other"), Some(&s2.id.to_string()));
    }

    /// Clones share one lock, so a snapshot still queued keeps its session
    /// busy after the tab that sent it let go.
    #[test]
    fn a_claim_stays_busy_until_its_last_clone_drops() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let claim = claim_id(tmp.path(), id);
        let queued = claim.clone();

        drop(claim);
        let err = SessionClaim::acquire_in(id, tmp.path()).unwrap_err();
        assert!(
            matches!(err, SessionError::Busy { id: busy, .. } if busy == id),
            "{SHARED_CLAIM_HELD}"
        );

        drop(queued);
        SessionClaim::acquire_in(id, tmp.path()).expect(SHARED_CLAIM_HELD);
    }

    /// One live owner per session: `-r` and `delete` refuse a held one, and
    /// the refusal says who holds it.
    #[test]
    fn a_busy_session_names_its_owner_until_it_lets_go() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let mut session: TestSession = Session::new("anthropic/claude-sonnet-4", "/tmp");
        session.id = id;
        session.push_message(user_message("hello"));
        let claim = claim_id(tmp.path(), id);
        session.save_to(&claim, tmp.path()).unwrap();

        let err = SessionClaim::acquire_in(id, tmp.path()).unwrap_err();
        let pid = process::id();
        assert!(
            matches!(err, SessionError::Busy { owner: Some(owner), .. } if owner == pid),
            "{OWNER_NAMED}: {err:?}"
        );
        assert!(err.to_string().contains(&pid.to_string()), "{OWNER_NAMED}");

        drop(claim);
        assert_eq!(
            read_owner(&lock_path(tmp.path(), id)),
            None,
            "{OWNER_FORGOTTEN}"
        );
    }

    #[test_case(true ; "busy_while_held")]
    #[test_case(false ; "claims_a_free_one")]
    #[tokio::test]
    async fn acquire_async_claims_only_a_free_session(held: bool) {
        let tmp = TempDir::new().unwrap();
        let state = StateDir::from_path(tmp.path().to_path_buf());
        let id = MakiId::generate();
        let _holder = held.then(|| SessionClaim::acquire(id, &state).expect(UNCLAIMED));

        match (held, SessionClaim::acquire_async(id, &state).await) {
            (true, Err(SessionError::Busy { id: busy, .. })) => assert_eq!(busy, id),
            (false, Ok(_claim)) => assert!(SessionClaim::is_held(id, &state), "{LOCK_WHILE_HELD}"),
            (held, claimed) => panic!("{BUSY_ONLY_WHILE_HELD}: held {held}, got {claimed:?}"),
        }
    }

    #[test]
    fn a_claim_does_not_cover_another_session() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut mine: TestSession = Session::new("m", "/project");
        let theirs: TestSession = Session::new("m", "/project");

        let err = mine.save_to(&claim_for(dir, &theirs), dir).unwrap_err();

        assert!(matches!(err, SessionError::ClaimMismatch { .. }));
        assert!(!jsonl_path(dir, mine.id).exists());
    }

    /// A plain file where `locks/` belongs stands in for NFS or a read-only
    /// state dir. Maki still writes there, just without the protection.
    #[test]
    fn a_session_is_still_written_where_locking_is_impossible() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        fs::write(locks_dir(dir), "").unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));

        let claim = SessionClaim::acquire_in(session.id, dir).expect("an unprotected claim");
        session.save_to(&claim, dir).unwrap();

        assert_eq!(
            TestSession::load_from(session.id, dir).unwrap().messages(),
            session.messages()
        );
    }

    /// A maki opened and quit never writes, and no delete will ever come for
    /// its id, so the claim must take its lock file along. A written session
    /// keeps its lock file, or a process already waiting on it could end up
    /// holding a lock nobody else can see.
    #[test_case(claim_new_id, false ; "an id nothing was written under")]
    #[test_case(claim_new_id, true ; "a written session")]
    #[test_case(SessionClaim::fresh, false ; "a fresh id nothing was written under")]
    #[test_case(SessionClaim::fresh, true ; "a fresh id with a transcript")]
    fn the_last_claim_keeps_its_lock_file_only_for_a_written_session(
        take_claim: fn(&StateDir) -> SessionClaim,
        written: bool,
    ) {
        let tmp = TempDir::new().unwrap();
        let storage = StateDir::from_path(tmp.path().to_path_buf());
        let dir = tmp.path().join(SESSIONS_DIR);
        let claim = take_claim(&storage);
        let mut session: TestSession = Session::new("m", "/project");
        session.id = claim.id();
        assert!(lock_path(&dir, session.id).exists(), "{LOCK_WHILE_HELD}");
        if written {
            session.save_to(&claim, &dir).unwrap();
        }

        drop(claim);

        assert_eq!(lock_path(&dir, session.id).exists(), written);
    }

    #[test]
    fn a_claim_on_a_legacy_named_session_keeps_its_lock_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        session.id = id;
        write_legacy_jsonl(&dir.join(format!("{LEGACY_HEX_ID}.jsonl")), &session);

        drop(claim_id(dir, id));

        assert!(lock_path(dir, id).exists(), "{LEGACY_LOCK_KEPT}");
    }

    #[test]
    fn claim_and_load_refuses_a_held_session() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let _elsewhere = claim_id(dir, session.id);

        let err = TestSession::claim_and_load_from(session.id, dir).unwrap_err();

        assert!(err.is_busy(), "{err}");
    }

    #[test]
    fn claim_latest_hands_back_the_claim_it_read_under() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let (latest, claim) = TestSession::claim_latest_in("/project", dir)
            .unwrap()
            .expect("the session is the cwd's latest");

        assert_eq!(latest.id, session.id);
        assert_eq!(claim.id(), session.id);
        assert!(
            SessionClaim::acquire_in(session.id, dir).is_err(),
            "{READ_UNDER_CLAIM}"
        );
    }

    /// Copying a session must not touch it, whoever holds it. A plain load
    /// would migrate this legacy file in place.
    #[test_case(false ; "a free session")]
    #[test_case(true ; "a session another process holds")]
    fn read_only_leaves_the_file_as_it_found_it(held_elsewhere: bool) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        session.id = id;
        session.push_message(user_message("legacy"));
        let legacy_path = dir.join(format!("{LEGACY_HEX_ID}.jsonl"));
        write_legacy_jsonl(&legacy_path, &session);
        let before = fs::read(&legacy_path).unwrap();
        let _elsewhere = held_elsewhere.then(|| claim_id(dir, id));

        let read = TestSession::read_only_from(id, dir).unwrap();

        assert_eq!(read.messages().len(), 1);
        assert_eq!(fs::read(&legacy_path).unwrap(), before);
        assert!(!jsonl_path(dir, id).exists());
    }

    /// Unlinking the lock while another holder still writes the id would let a
    /// third process lock a fresh file next to it.
    #[test]
    fn a_delete_leaves_the_lock_file_to_the_last_holder() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        let claim = claim_for(dir, &session);
        session.save_to(&claim, dir).unwrap();
        let other_holder = claim.clone();

        TestSession::delete_from(&claim, dir).unwrap();
        drop(claim);
        assert!(lock_path(dir, session.id).exists(), "{LOCK_WHILE_HELD}");

        drop(other_holder);
        assert!(!lock_path(dir, session.id).exists(), "{NO_ORPHAN_LOCK}");
    }

    /// The rewrite renames a new file over the one the cursor holds open, so an
    /// append through that cursor would land in a file nothing reads.
    #[test]
    fn persist_after_a_rewrite_lands_in_the_live_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        let claim = claim_for(dir, &session);
        session.push_message(user_message("first"));
        claim.persist(&session).unwrap();
        session.push_message(user_message("second"));
        session.save_to(&claim, dir).unwrap();

        session.push_message(user_message("third"));
        claim.persist(&session).unwrap();

        assert_eq!(
            TestSession::load_from(session.id, dir).unwrap().messages(),
            session.messages()
        );
    }

    #[test]
    fn delete_nonexistent_returns_not_found() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let err = TestSession::delete_from(&claim_id(tmp.path(), id), tmp.path()).unwrap_err();
        assert!(matches!(
            err,
            SessionError::Storage(StorageError::NotFound(_))
        ));
    }

    #[test_case("550e8400-e29b-41d4-a716-446655440000")]
    #[test_case("550e8400e29b41d4a716446655440000")]
    fn delete_legacy_hex_filename_removes_file(legacy: &str) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        let id: MakiId = legacy.parse().unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        session.id = id;
        session.push_message(user_message("legacy"));
        let legacy_path = dir.join(format!("{legacy}.jsonl"));
        write_legacy_jsonl(&legacy_path, &session);

        TestSession::delete_from(&claim_id(dir, id), dir).unwrap();
        assert!(!legacy_path.exists());
        let canonical = jsonl_path(dir, id);
        assert!(!canonical.exists());
    }

    #[test]
    fn rewrite_removes_legacy_named_files() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        let id: MakiId = LEGACY_HEX_ID.parse().unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        session.id = id;
        session.push_message(user_message("legacy"));

        let legacy_jsonl = dir.join(format!("{LEGACY_HEX_ID}.jsonl"));
        write_legacy_jsonl(&legacy_jsonl, &session);

        let _log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        assert!(!legacy_jsonl.exists());
        assert!(jsonl_path(dir, id).exists());
    }

    #[test]
    fn load_migration_does_not_steal_latest_pointer() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        let mut newest: TestSession = Session::new("m", "/project");
        newest.title = "newest".into();
        save_with_time(&mut newest, dir, 3000);

        let mut older: TestSession = Session::new("m", "/project");
        older.id = LEGACY_HEX_ID.parse().unwrap();
        older.title = "older".into();
        older.updated_at = 1000;
        let legacy_path = dir.join(format!("{LEGACY_HEX_ID}.jsonl"));
        write_legacy_jsonl(&legacy_path, &older);

        // Opening the older session migrates it to canonical jsonl, but must not
        // repoint cwd→latest at it.
        let loaded = TestSession::load_from(older.id, dir).unwrap();
        assert_eq!(loaded.title, "older");
        assert!(!legacy_path.exists());

        let latest = TestSession::claim_latest_in("/project", dir)
            .unwrap()
            .unwrap()
            .0;
        assert_eq!(latest.title, "newest");
    }

    #[test]
    fn load_surfaces_corrupt_header_id() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let id = MakiId::generate();
        let mut session: TestSession = Session::new("m", "/project");
        session.id = id;

        let path = jsonl_path(dir, id);
        write_legacy_jsonl(&path, &session);

        let corrupted =
            fs::read_to_string(&path)
                .unwrap()
                .replacen(&id.to_string(), "not-a-valid-id", 1);
        fs::write(&path, corrupted).unwrap();

        let err = TestSession::load_from(id, dir).unwrap_err();
        assert!(matches!(err, SessionError::CorruptHeaderId { .. }));
    }

    #[test]
    fn remove_from_cwd_index_matches_legacy_hex_value() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();

        let legacy = "550e8400-e29b-41d4-a716-446655440000";
        let id: MakiId = legacy.parse().unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        session.id = id;

        let mut index: HashMap<String, String> = HashMap::new();
        index.insert("/project".into(), legacy.to_string());
        fs::write(
            dir.join(CWD_INDEX_FILE),
            serde_json::to_vec(&index).unwrap(),
        )
        .unwrap();

        super::remove_from_cwd_index(dir, session.id).unwrap();
        let after = load_cwd_index(dir);
        assert!(!after.contains_key("/project"));
    }

    #[test]
    fn recorded_cwds_lists_the_directory_a_session_ran_in() {
        const SESSION_CWD: &str = "/project/src";
        let tmp = TempDir::new().unwrap();
        let state = StateDir::from_path(tmp.path().to_path_buf());
        let mut session: TestSession = Session::new("m", SESSION_CWD);
        session.save(&claim_in(&state, &session), &state).unwrap();

        assert_eq!(
            super::recorded_cwds(&state.path().join(SESSIONS_DIR), ALL_RECORDED),
            vec![SESSION_CWD.to_owned()]
        );
    }

    /// The freeze that reads this index pays filesystem work per entry, and
    /// the index only ever grows, so it has to stop somewhere. It stops at the
    /// oldest sessions, which are the directories nobody opens any more.
    #[test]
    fn recorded_cwds_keeps_the_most_recent_within_the_limit() {
        const LIMIT: usize = 3;
        const OLD: &str = "/project/old";
        const NEWER: &str = "/project/newer";
        const NEWEST: &str = "/project/newest";
        const FORGOTTEN: &str = "/project/forgotten";
        const SESSIONS: [(&str, &str); 4] = [
            (OLD, "017f0000-0000-7000-8000-000000000001"),
            (NEWER, "018f0000-0000-7000-8000-000000000002"),
            (NEWEST, "019f0000-0000-7000-8000-000000000003"),
            // A version 4 id from before time-ordered ids, which says nothing
            // about when it was used and so goes last.
            (FORGOTTEN, LEGACY_HEX_ID),
        ];
        let tmp = TempDir::new().unwrap();
        for (cwd, id) in SESSIONS {
            update_cwd_index(tmp.path(), cwd, id.parse().unwrap()).unwrap();
        }

        assert_eq!(
            super::recorded_cwds(tmp.path(), LIMIT),
            vec![NEWEST.to_owned(), NEWER.to_owned(), OLD.to_owned()]
        );
    }

    #[test]
    #[cfg(unix)]
    fn recorded_cwds_resolves_a_session_recorded_through_a_symlink() {
        const PROJECT_DIR: &str = "project";
        const LINK_NAME: &str = "link";
        let tmp = TempDir::new().unwrap();
        let state = StateDir::from_path(tmp.path().join("state"));
        let root = tmp.path().join(PROJECT_DIR);
        fs::create_dir_all(&root).unwrap();
        let link = tmp.path().join(LINK_NAME);
        std::os::unix::fs::symlink(&root, &link).unwrap();

        let mut session: TestSession = Session::new("m", link.to_str().unwrap());
        session.save(&claim_in(&state, &session), &state).unwrap();

        assert_eq!(
            super::recorded_cwds(&state.path().join(SESSIONS_DIR), ALL_RECORDED),
            vec![canonical_key(&root).to_str().unwrap().to_owned()]
        );
    }

    #[test]
    fn title_unicode_safe() {
        let input = "あ".repeat(100);
        let title = generate_title(&[user_message(&input)]);
        assert!(title.len() <= MAX_TITLE_LEN * 4);
        assert!(title.is_char_boundary(title.len()));
    }

    /// A torn tail is what a crash mid-append leaves behind, and the file is
    /// the only thing standing between the user and their conversation, so the
    /// cursor `rewrite` hands back must describe the file it just wrote.
    #[test]
    fn rewrite_replaces_a_torn_file_and_keeps_appending() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        drop(SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap());

        let path = jsonl_path(dir, session.id);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"t\":\"msg\",\"d\":{\"trun").unwrap();
        drop(file);

        session.push_message(assistant_message("reply"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();
        session.push_message(user_message("second"));
        log.append(&claim_for(dir, &session), &session).unwrap();
        drop(log);

        let reloaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&reloaded, &session);
    }

    #[test]
    fn load_newer_version_jsonl_names_the_format() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let found = LOG_FORMAT_VERSION + 1;
        let bad_header = serde_json::json!({
            "t": "header",
            "v": found,
            "id": "01965087-4c71-7f00-8000-000000000000",
            "model": "m",
            "cwd": "/tmp",
            "created_at": 0
        });
        let id: MakiId = "01965087-4c71-7f00-8000-000000000000".parse().unwrap();
        let path = jsonl_path(dir, id);
        fs::write(&path, format!("{}\n", bad_header)).unwrap();

        let err = TestSession::load_from(id, dir).unwrap_err();
        assert!(matches!(err, SessionError::NewerLogFormat { found: f } if f == found));
        let message = err.to_string();
        assert!(
            message.contains(&format!("{NEWER_LOG_FORMAT} {found}")),
            "{message}"
        );
    }

    #[test_case(OLDEST_LOG_FORMAT_VERSION, true      ; "oldest_still_read")]
    #[test_case(LOG_FORMAT_VERSION, true             ; "current_read")]
    #[test_case(OLDEST_LOG_FORMAT_VERSION - 1, false ; "older_than_oldest_refused")]
    #[test_case(LOG_FORMAT_VERSION + 1, false        ; "newer_refused")]
    fn log_format_versions_this_build_reads(v: u32, readable: bool) {
        assert_eq!(check_log_format(v).is_ok(), readable);
    }

    #[test_case(StoredThinking::Off ; "off")]
    #[test_case(StoredThinking::Adaptive ; "adaptive")]
    #[test_case(StoredThinking::Effort { level: Effort::XHigh } ; "effort")]
    #[test_case(StoredThinking::Budget { tokens: 4096 } ; "budget")]
    fn stored_thinking_serde_round_trip(variant: StoredThinking) {
        let json = serde_json::to_string(&variant).unwrap();
        let parsed: StoredThinking = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, variant);
    }

    #[test_case("off", Ok(StoredThinking::Off) ; "off")]
    #[test_case("adaptive", Ok(StoredThinking::Adaptive) ; "adaptive")]
    #[test_case(" adaptive ", Ok(StoredThinking::Adaptive) ; "trims_whitespace")]
    #[test_case("4096", Ok(StoredThinking::Budget { tokens: 4096 }) ; "valid_budget")]
    #[test_case("1", Ok(StoredThinking::Budget { tokens: 1 }) ; "minimum_budget")]
    #[test_case("0", Err(ThinkingParseError::BudgetZero) ; "budget_zero")]
    #[test_case("fast", Err(ThinkingParseError::Unknown("fast".into())) ; "garbage")]
    #[test_case("high", Ok(StoredThinking::Effort { level: Effort::High }) ; "effort_level")]
    fn parse_setting(input: &str, expected: Result<StoredThinking, ThinkingParseError>) {
        assert_eq!(StoredThinking::parse_setting(input), expected);
    }

    // Six ascending values in a six-variant enum also proves ALL is complete.
    #[test]
    fn effort_all_ascending_with_increasing_percent() {
        for pair in Effort::ALL.windows(2) {
            assert!(pair[0] < pair[1], "ALL must be ascending");
            assert!(
                pair[0].percent() < pair[1].percent(),
                "percent must be strictly increasing"
            );
        }
    }

    #[test]
    fn effort_wire_strings_round_trip() {
        let expected = ["minimal", "low", "medium", "high", "xhigh", "max"];
        for (e, s) in Effort::ALL.into_iter().zip(expected) {
            assert_eq!(e.as_str(), s);
            assert_eq!(s.parse::<Effort>(), Ok(e));
        }
    }

    #[test_case(Effort::High, &[Effort::Low, Effort::Medium, Effort::High], Effort::High ; "exact_match")]
    #[test_case(Effort::Max, &[Effort::Low, Effort::Medium, Effort::High], Effort::High ; "downgrade_to_nearest_lower")]
    #[test_case(Effort::Minimal, &[Effort::Low, Effort::Medium], Effort::Low ; "below_lowest_takes_lowest")]
    #[test_case(Effort::Medium, &[], Effort::Medium ; "empty_supported_keeps_self")]
    #[test_case(Effort::Max, &[Effort::High, Effort::XHigh], Effort::XHigh ; "glm_max_snaps_to_xhigh")]
    fn effort_snap(level: Effort, supported: &[Effort], expected: Effort) {
        assert_eq!(level.snap(supported), expected);
    }

    #[test_case(Effort::Minimal, 32_768, 3_276 ; "minimal_ten_percent")]
    #[test_case(Effort::Medium, 32_768, 13_107 ; "medium_forty_percent")]
    #[test_case(Effort::Max, 32_768, 32_768 ; "max_full_budget")]
    #[test_case(Effort::Minimal, 4_096, 1_024 ; "small_max_floors_at_min")]
    #[test_case(Effort::Max, 512, 1_024 ; "tiny_max_raised_to_floor")]
    fn effort_budget(level: Effort, max: u32, expected: u32) {
        assert_eq!(level.budget(max), expected);
    }

    #[test_case(32_768, 32_768, Effort::Max ; "full_budget_is_max")]
    #[test_case(64_000, 32_768, Effort::Max ; "above_max_is_max")]
    #[test_case(0, 32_768, Effort::Minimal ; "zero_is_minimal")]
    #[test_case(13_107, 32_768, Effort::Medium ; "forty_percent_is_medium")]
    #[test_case(1_024, 0, Effort::Max ; "zero_max_saturates")]
    fn effort_from_budget(n: u32, max: u32, expected: Effort) {
        assert_eq!(Effort::from_budget(n, max), expected);
    }

    #[test]
    fn effort_budget_round_trips_at_realistic_max() {
        const MAX: u32 = 32_768;
        for e in Effort::ALL {
            assert_eq!(Effort::from_budget(e.budget(MAX), MAX), e);
        }
    }

    #[test]
    fn session_meta_backward_compat_defaults() {
        let json = r#"{"mode":"build"}"#;
        let meta: super::SessionMeta = serde_json::from_str(json).unwrap();
        assert!(meta.thinking.is_none());
        assert!(!meta.fast);
        assert!(!meta.workflow);
        assert!(meta.yolo.is_none());
    }

    #[test]
    fn session_meta_persists_through_save_load() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.meta.thinking = Some(StoredThinking::Budget { tokens: 8192 });
        session.meta.fast = true;
        session.meta.workflow = true;
        session.meta.yolo = Some(true);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(
            loaded.meta.thinking,
            Some(StoredThinking::Budget { tokens: 8192 })
        );
        assert!(loaded.meta.fast);
        assert!(loaded.meta.workflow);
        assert_eq!(loaded.meta.yolo, Some(true));
    }

    #[test]
    fn crash_recovery_preserves_tool_outputs_around_corrupt_line() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        session
            .tool_outputs
            .insert("t1".into(), Arc::new(serde_json::json!({"result": "ok"})));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();
        log.append(&claim_for(dir, &session), &session).unwrap();

        let path = jsonl_path(dir, session.id);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"CORRUPT\n").unwrap();
        drop(file);
        append_raw_msg(&path, user_message("second"));

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 2);
        assert!(loaded.tool_outputs().contains_key("t1"));
    }

    /// A log whose header is unreadable is not an empty slot: the file is
    /// there, and a caller that creates a session on `NotFound` would write
    /// over whatever it holds.
    #[test]
    fn corrupt_header_line_only_is_not_reported_as_missing() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let id: MakiId = "01965087-4c71-7f00-8000-000000000000".parse().unwrap();
        let path = jsonl_path(dir, id);
        fs::write(&path, "NOT_A_HEADER\n").unwrap();

        let err = TestSession::load_from(id, dir).unwrap_err();
        assert!(matches!(err, SessionError::MissingHeader { .. }), "{err}");
        assert!(!err.is_not_found());
    }

    #[test]
    fn empty_lines_in_jsonl_are_skipped() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("msg"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let path = jsonl_path(dir, session.id);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"\n\n\n").unwrap();
        drop(file);
        append_raw_msg(&path, user_message("after"));

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 2);
    }

    #[test_case(br#"{"t":"future_type","d":{}}"# ; "unknown_type")]
    #[test_case(br#"{"t":"frame","d":{"system":"s"}}"# ; "malformed_frame")]
    fn unparseable_record_is_skipped(record: &[u8]) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let path = jsonl_path(dir, session.id);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(record).unwrap();
        file.write_all(b"\n").unwrap();
        drop(file);
        append_raw_msg(&path, user_message("second"));

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 2);
    }

    #[test]
    fn scan_returns_latest_title_after_multiple_appends() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.title = "v1".into();
        session.push_message(assistant_message("reply"));
        log.append(&claim_for(dir, &session), &session).unwrap();

        session.title = "v2".into();
        session.push_message(user_message("second"));
        log.append(&claim_for(dir, &session), &session).unwrap();

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "v2");
    }

    #[test]
    fn scan_returns_default_title_for_header_only_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let session: TestSession = Session::new("m", "/project");
        let path = jsonl_path(dir, session.id);
        let header = serde_json::json!({"t":"header","v":2,"id":session.id,"model":"m","cwd":"/project","created_at":0});
        fs::write(&path, format!("{}\n", header)).unwrap();

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, DEFAULT_TITLE);
        let written = file_signature(&path).unwrap().1 / MS_PER_SECOND;
        assert_eq!(list[0].updated_at, written, "{NOT_LAST_FOR_GOOD}");
    }

    fn tear(path: &Path, torn: &[u8]) {
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(torn).unwrap();
    }

    /// A crash inside an append leaves half of it, which can be as large as a
    /// tool output. `--continue` and the picker go by the record before it.
    #[test_case(1 ; "a_short_tail")]
    #[test_case(TAIL_BUF as usize * 3 ; "a_long_one")]
    fn scan_reads_past_a_torn_append(len: usize) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut torn: TestSession = Session::new("m", "/project");
        torn.set_title(TYPED_PROMPT.into());
        torn.updated_at = 200;
        SessionLog::rewrite(dir, &claim_for(dir, &torn), &torn).unwrap();
        let whole = serde_json::json!({"t":"msg","d": assistant_message(&"x".repeat(len))});
        let half = format!(r#"{{"t":"meta","title":"{}"#, "y".repeat(len));
        tear(
            &jsonl_path(dir, torn.id),
            format!("{whole}\n{half}").as_bytes(),
        );
        let mut older: TestSession = Session::new("m", "/project");
        older.updated_at = 100;
        SessionLog::rewrite(dir, &claim_for(dir, &older), &older).unwrap();

        let list = TestSession::list_in("/project", dir).unwrap();
        let told: Vec<_> = list.iter().map(|s| (s.id, s.updated_at)).collect();
        assert_eq!(
            told,
            [(torn.id, 200), (older.id, 100)],
            "{NOT_LAST_FOR_GOOD}"
        );
        assert_eq!(list[0].title, TYPED_PROMPT);
    }

    /// A session with a torn end still counts in a usage report.
    #[test]
    fn scan_usage_reads_past_a_torn_append() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("p/m", "/project");
        let used = StoredTokenUsage {
            input: 7,
            ..StoredTokenUsage::default()
        };
        session.add_model_usage("m", "p", used);
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        tear(&jsonl_path(dir, session.id), br#"{"t":"meta","title":"ha"#);

        let usage = scan_usage(dir).unwrap();
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].usage_by_spec["p/m"], used);
    }

    /// An older build cached a time of zero for a file with a torn end, and the
    /// file does not change until somebody opens it.
    #[test]
    fn scan_takes_no_time_of_zero_from_the_cache() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        TestSession::list_in("/project", dir).unwrap();
        let cache_path = dir.join(SCAN_CACHE_FILE);
        let cached = fs::read_to_string(&cache_path).unwrap();
        let time = format!(r#""updated_at":{}"#, session.updated_at);
        fs::write(&cache_path, cached.replace(&time, r#""updated_at":0"#)).unwrap();

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(
            list[0].updated_at, session.updated_at,
            "{NOT_LAST_FOR_GOOD}"
        );
    }

    #[test]
    fn a_file_that_tells_no_time_is_scanned_once() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.updated_at = 0;
        SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();
        let path = jsonl_path(dir, session.id);
        let log = OpenOptions::new().append(true).open(path).unwrap();
        log.set_modified(UNIX_EPOCH).unwrap();
        TestSession::list_in("/project", dir).unwrap();
        tamper_cached_title(dir, session.id);

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(list[0].title, TAMPERED_TITLE);
    }

    #[test]
    fn scan_handles_large_meta_record() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("msg"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        session.title = "big-meta".into();
        session.meta.input_draft = Some("x".repeat(TAIL_BUF as usize * 2));
        session.push_message(assistant_message("reply"));
        log.append(&claim_for(dir, &session), &session).unwrap();

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "big-meta");
    }

    // -- The log never guesses --

    const PROPERTY_SEED: u64 = 0x2545_F491_4F6C_DD1D;
    const PROPERTY_STEPS: usize = 500;
    const MUTATION_KINDS: u64 = 10;
    const EXTERNAL_TRUNCATION: u64 = 12;

    /// Deterministic xorshift so a failure is always the same failure.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    fn tool_message(id: &str) -> Value {
        serde_json::json!({ "role": "assistant", "tool": id })
    }

    fn tool_ids(m: &Value) -> Vec<String> {
        m.get("tool")
            .and_then(Value::as_str)
            .map(|s| vec![s.to_owned()])
            .unwrap_or_default()
    }

    /// What the storage writer does: append while the epoch holds, rewrite the
    /// whole file otherwise.
    fn write_through(log: &mut SessionLog, dir: &Path, session: &TestSession) {
        let claim = claim_for(dir, session);
        match log.append(&claim, session) {
            Err(SessionError::LogDiverged { .. }) => {
                *log = SessionLog::rewrite(dir, &claim, session).unwrap()
            }
            other => other.unwrap(),
        }
    }

    #[track_caller]
    fn assert_same_session(loaded: &TestSession, expected: &TestSession) {
        assert_eq!(loaded.messages(), expected.messages(), "messages");
        assert_eq!(loaded.tool_outputs(), expected.tool_outputs(), "outputs");
        assert_eq!(
            loaded.subagent_messages(),
            expected.subagent_messages(),
            "subagent messages",
        );
        assert_eq!(loaded.title, expected.title, "title");
        assert_eq!(loaded.meta, expected.meta, "meta");
        assert_eq!(loaded.frame(), expected.frame(), "frame");
        assert_eq!(loaded.updated_at, expected.updated_at, "updated_at");
    }

    fn mutate(session: &mut TestSession, rng: &mut Rng, step: usize) {
        let slot = format!("t{}", rng.below(4));
        match rng.below(MUTATION_KINDS) {
            0 => session.push_message(user_message(&format!("msg-{step}"))),
            1 => {
                session.push_message(tool_message(&slot));
                session.push_message(assistant_message("reply"));
            }
            2 => session.insert_tool_output(slot, Arc::new(Value::from(format!("out-{step}")))),
            3 => {
                let len = rng.below(4) as usize;
                let msgs = (0..len)
                    .map(|i| user_message(&format!("sub-{i}")))
                    .collect();
                session.set_subagent_messages(slot, msgs, no_tool_ids);
            }
            4 => {
                let len = session.messages().len();
                session.truncate_messages(len.saturating_sub(1 + rng.below(3) as usize));
            }
            5 => session.replace_messages(vec![user_message(&format!("fresh-{step}"))]),
            6 => session.prune_orphans([], tool_ids),
            7 => session.set_frame(Some(Arc::new(StoredFrame::new(
                format!("system-{step}"),
                format!("hash-{step}"),
                Default::default(),
                Vec::new(),
            )))),
            8 => session.set_frame(None),
            _ => {
                session.set_title(format!("title-{step}"));
                session.set_meta(SessionMeta {
                    input_draft: Some(format!("draft-{step}")),
                    ..session.meta.clone()
                });
            }
        }
    }

    /// Every mutation kind in random order, snapshots dropped here and there
    /// like the writer coalescing them, and the file clobbered now and then.
    /// Whatever the script, reloading must give back the live session.
    #[test]
    fn random_mutation_script_round_trips_through_the_log() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();
        let mut rng = Rng(PROPERTY_SEED);

        for step in 0..PROPERTY_STEPS {
            mutate(&mut session, &mut rng, step);
            // Dropping a snapshot is what coalescing does, and the next write
            // must still land on a file that matches.
            if rng.below(3) == 0 {
                continue;
            }
            if rng.below(EXTERNAL_TRUNCATION) == 0 {
                let path = jsonl_path(dir, session.id);
                let len = std::fs::metadata(&path).unwrap().len();
                OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_len(len / 2)
                    .unwrap();
            }
            write_through(&mut log, dir, &session);
        }
        write_through(&mut log, dir, &session);

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    /// The disk fills up in the middle of a record, or takes an append and fails
    /// to sync it. The file stays as it was, or the next write starts it over.
    #[test_case(Some(HALF_A_RECORD), false ; "full_in_the_first_record")]
    #[test_case(Some(RECORD_AND_A_HALF), false ; "full_in_the_next_one")]
    #[test_case(Some(RECORD_AND_A_HALF), true ; "full_and_stuck_with_the_rest")]
    #[test_case(None, false ; "a_sync_that_fails")]
    #[test_case(None, true ; "a_sync_that_fails_and_stays")]
    fn a_failed_append_hides_nothing(takes: Option<usize>, keeps_the_rest: bool) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hello"));
        let claim = claim_for(dir, &session);
        claim.persist(&session).unwrap();
        let before = fs::read(jsonl_path(dir, session.id)).unwrap();

        session.push_message(assistant_message("reply"));
        session.insert_tool_output("t".into(), Arc::new(Value::from("out")));
        FAULT.set(Some(Fault {
            takes,
            keeps_the_rest,
        }));
        assert!(claim.persist(&session).is_err());
        FAULT.set(None);
        if !keeps_the_rest {
            let after = fs::read(jsonl_path(dir, session.id)).unwrap();
            assert_eq!(after, before, "{HALF_RECORD}");
        }

        session.push_message(user_message("after"));
        claim.persist(&session).unwrap();
        session.push_message(assistant_message("and after that"));
        claim.persist(&session).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
        let log = fs::read_to_string(jsonl_path(dir, session.id)).unwrap();
        for line in log.lines() {
            serde_json::from_str::<Value>(line).expect(NOTHING_HIDDEN);
        }
    }

    #[cfg(unix)]
    #[derive(Clone, Copy)]
    enum Lost {
        Deleted,
        /// Another file of the same length took its place.
        Replaced,
    }

    /// The open file takes every append and nobody finds it any more.
    #[cfg(unix)]
    #[test_case(Lost::Deleted ; "deleted")]
    #[test_case(Lost::Replaced ; "replaced")]
    fn an_orphaned_log_is_written_in_full(lost: Lost) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hello"));
        let claim = claim_for(dir, &session);
        claim.persist(&session).unwrap();
        let path = jsonl_path(dir, session.id);
        match lost {
            Lost::Deleted => fs::remove_file(&path).unwrap(),
            Lost::Replaced => {
                let other = dir.join("other");
                fs::copy(&path, &other).unwrap();
                fs::rename(&other, &path).unwrap();
            }
        }

        session.push_message(assistant_message("reply"));
        claim.persist(&session).unwrap();
        session.push_message(user_message("again"));
        claim.persist(&session).unwrap();

        let loaded = TestSession::load_from(session.id, dir).expect(NOT_IN_VAIN);
        assert_same_session(&loaded, &session);
    }

    /// What another process wrote in place of the log, longer or not, is the only
    /// copy of it. A filesystem that names a file anew at each look shows the
    /// same length, and gets no archive for each write.
    #[cfg(unix)]
    #[test_case(true, false ; "of_another_process")]
    #[test_case(true, true ; "of_another_process_after_a_write_that_failed")]
    #[test_case(false, false ; "our_own_under_a_new_inode")]
    fn a_file_in_place_of_the_log_is_archived_once(is_foreign: bool, fails_first: bool) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hello"));
        let claim = claim_for(dir, &session);
        claim.persist(&session).unwrap();
        let path = jsonl_path(dir, session.id);
        let other = dir.join("other");
        let mut theirs = Vec::new();
        for reply in ["one", "two", "three"] {
            fs::copy(&path, &other).unwrap();
            if is_foreign && theirs.is_empty() {
                append_raw_msg(&other, assistant_message("theirs"));
                theirs = fs::read(&other).unwrap();
            }
            fs::rename(&other, &path).unwrap();
            // One that starts the file over anyway.
            session.set_model(reply.into());
            session.push_message(user_message(reply));
            session.push_message(assistant_message(reply));
            if fails_first {
                let blocker = temp_path(&path);
                fs::create_dir(&blocker).unwrap();
                assert!(claim.persist(&session).is_err());
                fs::remove_dir(&blocker).unwrap();
            }
            claim.persist(&session).unwrap();
        }

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
        let windows = TestSession::archive_windows_in(session.id, dir);
        assert_eq!(windows.len(), usize::from(is_foreign), "{ONLY_THEIRS}");
        if is_foreign {
            assert_eq!(windows[0].sealed_by, SealedBy::Unknown);
            let archive = &archive_paths(dir, session.id)[0];
            assert_eq!(fs::read(archive).unwrap(), theirs, "{ONLY_THEIRS}");
        }
    }

    /// A session of two messages whose file ends in `tail`, just loaded.
    fn loaded_with_tail(dir: &Path, tail: &[u8]) -> (TestSession, SessionClaim) {
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hello"));
        session.push_message(assistant_message("reply"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        tear(&jsonl_path(dir, session.id), tail);
        TestSession::claim_and_load_from(session.id, dir).unwrap()
    }

    #[test_case(&[NEWER_RECORD] ; "a_record")]
    #[test_case(&[NEWER_RECORD, META, FRAME] ; "a_record_before_known_ones")]
    #[test_case(&[META, NEWER_META] ; "the_last_meta")]
    #[test_case(&[FRAME, NEWER_FRAME] ; "the_last_frame")]
    fn what_a_newer_build_wrote_is_archived_once(tail: &[&str]) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let (mut session, claim) = loaded_with_tail(dir, tail.concat().as_bytes());
        let found = fs::read(jsonl_path(dir, session.id)).unwrap();

        for model in ["one", "two"] {
            session.push_message(user_message(model));
            claim.persist(&session).unwrap();
            session.set_model(model.into());
            claim.persist(&session).unwrap();
        }
        drop(claim);
        let (mut session, claim) = TestSession::claim_and_load_from(session.id, dir).unwrap();
        session.save_to(&claim, dir).unwrap();

        let windows = TestSession::archive_windows_in(session.id, dir);
        assert_eq!(windows.len(), 1, "{KEPT_AS_FOUND}");
        assert_eq!(windows[0].sealed_by, SealedBy::Unknown);
        let archive = &archive_paths(dir, session.id)[0];
        assert_eq!(fs::read(archive).unwrap(), found, "{KEPT_AS_FOUND}");
    }

    #[test]
    fn a_cut_of_a_newer_file_archives_once_and_says_so() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let (mut session, claim) = loaded_with_tail(dir, NEWER_RECORD.as_bytes());

        claim.persist_before_cut(&session).unwrap();
        session.truncate_messages(1);
        claim.persist(&session).unwrap();

        let windows = TestSession::archive_windows_in(session.id, dir);
        assert_eq!(windows.len(), 1, "{KEPT_AS_FOUND}");
        assert_eq!(windows[0].sealed_by, SealedBy::Rewind);
    }

    /// A crash leaves the start of a record, or zeros where the disk never got
    /// the bytes. An older build could write on behind that. A meta or frame with
    /// a later one behind it is read by no build.
    #[test_case(b"" ; "whole")]
    #[test_case(br#"{"t":"msg","d":{"trun"# ; "torn_message")]
    #[test_case(br#"{"t":"hologram","d":{"trun"# ; "torn_newer_record")]
    #[test_case(b"{\"t\":\"out\",\0\0\0\0\n" ; "zeros")]
    #[test_case(b"{\"t\":\"out\",{\"t\":\"out\",\"id\":\"a\",\"d\":1}\n" ; "torn_and_written_on")]
    #[test_case(&[NEWER_META, META].concat().into_bytes() ; "a_meta_with_a_later_one")]
    #[test_case(&[NEWER_FRAME, FRAME].concat().into_bytes() ; "a_frame_with_a_later_one")]
    fn what_no_build_would_read_is_not_archived(tail: &[u8]) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let (mut session, claim) = loaded_with_tail(dir, tail);

        session.set_title(TYPED_PROMPT.into());
        claim.persist(&session).unwrap();

        assert!(
            !archive_dir_for(dir, session.id).exists(),
            "{NOTHING_TO_KEEP}"
        );
    }

    /// Only the lock says that nobody else is writing the temp file.
    #[test_case(true ; "under_a_lock")]
    #[test_case(false ; "without_one")]
    fn a_temp_file_goes_with_the_write_or_the_session_it_was_for(is_locked: bool) {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        if !is_locked {
            fs::write(locks_dir(dir), "").unwrap();
        }
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hello"));
        let claim = claim_for(dir, &session);
        let left = temp_path(&jsonl_path(dir, session.id));
        FAULT.set(Some(Fault {
            takes: Some(HALF_A_RECORD),
            keeps_the_rest: false,
        }));
        assert!(claim.persist(&session).is_err());
        FAULT.set(None);
        assert_eq!(left.exists(), !is_locked, "{TEMP_LEFT}");

        claim.persist(&session).unwrap();
        fs::write(&left, "").unwrap();
        TestSession::delete_from(&claim, dir).unwrap();
        assert_eq!(left.exists(), !is_locked, "{TEMP_LEFT}");
    }

    /// The rewrite needs room for the whole session, the append only for what is
    /// new.
    #[test]
    fn a_bloated_log_that_cannot_be_rewritten_still_grows() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hello"));
        let claim = claim_for(dir, &session);
        claim.persist(&session).unwrap();
        let path = jsonl_path(dir, session.id);
        let blocker = temp_path(&path);
        let records = |path: &Path| {
            let log = fs::read_to_string(path).unwrap();
            log.lines()
                .filter(|line| line.contains(r#""t":"meta""#))
                .count()
        };
        let bloat = || {
            let mut cursor = claim.0.cursor.lock().unwrap();
            cursor.as_mut().unwrap().appends = MAX_APPENDS;
        };

        fs::create_dir(&blocker).unwrap();
        bloat();
        for reply in ["one", "two"] {
            session.push_message(user_message(reply));
            claim.persist(&session).expect(STILL_GROWS);
        }
        assert_eq!(records(&path), 3, "{STILL_GROWS}");
        assert_same_session(&TestSession::load_from(session.id, dir).unwrap(), &session);

        fs::remove_dir(&blocker).unwrap();
        bloat();
        session.push_message(user_message("three"));
        claim.persist(&session).unwrap();
        assert_eq!(records(&path), 1);
    }

    /// Without locks nothing keeps another process from a delete, so a writer
    /// that finds its file gone takes it as one. With them only its holder can
    /// delete it, and whoever asks for a save after that gets it.
    #[cfg(unix)]
    #[test]
    fn a_session_deleted_beside_an_unlocked_writer_stays_deleted() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        fs::write(locks_dir(dir), "").unwrap();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hello"));
        let claim = claim_for(dir, &session);
        claim.persist(&session).unwrap();
        TestSession::delete_from(&claim_for(dir, &session), dir).unwrap();

        session.push_message(assistant_message("reply"));
        assert!(claim.persist(&session).is_err_and(|e| e.is_not_found()));
        session.replace_messages(vec![user_message("compacted")]);
        assert!(claim.persist(&session).is_err_and(|e| e.is_not_found()));
        let gone = TestSession::load_from(session.id, dir);
        assert!(gone.is_err_and(|e| e.is_not_found()), "{STAYS_DELETED}");
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// The claim makes the first directories, long before the first write. One
    /// the user made stays as he made it, and a loose temp file an older build
    /// left behind does not hand its mode on.
    #[cfg(unix)]
    #[test_case(None, 0o700 ; "made_here")]
    #[test_case(Some(0o750), 0o750 ; "made_by_the_user")]
    fn only_its_owner_reads_a_session(made: Option<u32>, expected: u32) {
        let tmp = TempDir::new().unwrap();
        let state = StateDir::from_path(tmp.path().join("state"));
        let dir = state.path().join(SESSIONS_DIR);
        if let Some(made) = made {
            fs::create_dir_all(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(made)).unwrap();
        }
        let claim = SessionClaim::fresh(&state);
        assert_eq!(mode(&dir), expected, "{OWNER_ONLY}");
        let mut session: TestSession = Session::new("m", "/project");
        session.id = claim.id();
        let path = jsonl_path(&dir, session.id);
        let left = path.with_extension("jsonl.tmp");
        fs::write(&left, "").unwrap();
        fs::set_permissions(&left, fs::Permissions::from_mode(0o644)).unwrap();

        session.push_message(user_message("hello"));
        session.push_message(user_message("world"));
        claim.persist(&session).unwrap();
        // As an older build made it.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        session.truncate_messages(1);
        claim.persist(&session).unwrap();

        assert_eq!(mode(&dir), expected, "{OWNER_ONLY}");
        assert_eq!(mode(&path), 0o600, "{OWNER_ONLY}");
        let archives = archive_dir_for(&dir, session.id);
        assert_eq!(mode(&archives), 0o700, "{OWNER_ONLY}");
        let archives = archive_paths(&dir, session.id);
        assert_eq!(archives.len(), 1);
        assert_eq!(mode(&archives[0]), 0o600, "{OWNER_ONLY}");
    }

    /// The transcript is walked for dropped calls once per run of appends, or a
    /// long session pays for its whole length on every checkpoint.
    #[test]
    fn a_checkpoint_of_the_same_run_walks_no_transcript() {
        let walked = Cell::new(0);
        let count = |_: &Value| {
            walked.set(walked.get() + 1);
            Vec::new()
        };
        let mut session: Arc<TestSession> = Arc::new(Session::new("m", "/project"));
        let mut snapshot = HistorySnapshot::new(vec![user_message("hello")]);
        let meta = session.meta.clone();
        Session::checkpoint(
            &mut session,
            Some(&snapshot),
            meta.clone(),
            Value::Null,
            count,
            Vec::new,
        );
        walked.set(0);

        snapshot.messages = Arc::new(vec![user_message("hello"), assistant_message("reply")]);
        Session::checkpoint(
            &mut session,
            Some(&snapshot),
            meta,
            Value::Null,
            count,
            Vec::new,
        );

        assert_eq!(session.messages().len(), 2);
        assert_eq!(walked.get(), 0, "{WALKED}");
    }

    #[test]
    fn externally_truncated_log_is_rewritten_not_appended() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hello"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        let path = jsonl_path(dir, session.id);
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(0)
            .unwrap();

        session.push_message(assistant_message("reply"));
        assert!(matches!(
            log.append(&claim_for(dir, &session), &session),
            Err(SessionError::LogDiverged { .. }),
        ));
        drop(SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap());

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    /// `Arc::make_mut` deep-copies the session while the writer holds the last
    /// snapshot, and a checkpoint that changes nothing must not pay for it.
    #[test]
    fn unchanged_checkpoint_does_not_clone_the_session() {
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hello"));
        let snapshot = HistorySnapshot::new(session.messages().to_vec());
        let mut session = Arc::new(session);
        let meta = session.meta.clone();
        Session::checkpoint(
            &mut session,
            Some(&snapshot),
            meta.clone(),
            Value::Null,
            no_tool_ids,
            Vec::new,
        );

        let held = Arc::clone(&session);
        Session::checkpoint(
            &mut session,
            Some(&snapshot),
            meta.clone(),
            Value::Null,
            no_tool_ids,
            Vec::new,
        );
        assert!(Arc::ptr_eq(&held, &session), "no change, no clone");

        Session::checkpoint(
            &mut session,
            Some(&snapshot),
            SessionMeta {
                input_draft: Some("draft".into()),
                ..meta
            },
            Value::Null,
            no_tool_ids,
            Vec::new,
        );
        assert!(!Arc::ptr_eq(&held, &session));
        assert_eq!(session.meta.input_draft.as_deref(), Some("draft"));
        assert!(session.revision() > held.revision());
    }

    /// What the owner types sits in `meta`, so `content_revision` is what tells
    /// a keystroke, which can wait for the ones behind it, from a tool result,
    /// which has to be on disk before the next crash.
    #[test]
    fn a_meta_only_change_leaves_content_revision_alone() {
        let mut session: TestSession = Session::new("m", "/project");
        let (revision, content) = (session.revision(), session.content_revision());

        session.set_meta(SessionMeta {
            input_draft: Some(PENDING_DRAFT.into()),
            ..session.meta.clone()
        });
        assert!(session.revision() > revision, "still needs writing");
        assert_eq!(session.content_revision(), content, "but it can wait");

        session.push_message(user_message("hello"));
        assert!(session.content_revision() > content);
    }

    /// A writer kind only a newer maki knows must not lose this one the meta
    /// line it sits in.
    #[test_case("agent", StoredWriters::Agent ; "known")]
    #[test_case("from_the_future", StoredWriters::Unknown ; "from_a_newer_maki")]
    fn draft_writers_load(stored: &str, loaded: StoredWriters) {
        let mut meta = serde_json::to_value(SessionMeta::default()).unwrap();
        meta["input_draft_writers"] = json!(stored);

        let meta: SessionMeta = serde_json::from_value(meta).unwrap();

        assert_eq!(meta.input_draft_writers, Some(loaded));
    }

    /// A mutator called with the value already there is not a change, and a
    /// truncate that cuts nothing must leave the epoch alone or every open
    /// cursor into the log dies for nothing.
    #[test]
    fn no_op_mutators_leave_the_session_and_its_cursors_alone() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("a"));
        session.push_message(assistant_message("b"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();
        let (revision, updated_at, epoch) = (session.revision(), session.updated_at, session.epoch);

        session.set_title(session.title.clone());
        session.set_meta(session.meta.clone());
        session.truncate_messages(session.messages().len());
        session.truncate_messages(session.messages().len() + 1);

        assert_eq!(session.revision(), revision);
        assert_eq!(session.updated_at, updated_at);
        assert_eq!(session.epoch, epoch);

        session.push_message(user_message("c"));
        log.append(&claim_for(dir, &session), &session).unwrap();
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    /// The host checkpoints after each step, so one that only grew the message list
    /// must stay a small append instead of rewriting the whole file.
    #[test]
    fn successive_checkpoints_from_one_run_stay_appendable() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut produced = HistorySnapshot::new(vec![user_message("a")]);
        let mut session: Arc<TestSession> = Arc::new(Session::new("m", "/project"));
        let meta = session.meta.clone();
        Session::checkpoint(
            &mut session,
            Some(&produced),
            meta.clone(),
            Value::Null,
            no_tool_ids,
            Vec::new,
        );

        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();
        for step in 0..3 {
            Arc::make_mut(&mut produced.messages).push(assistant_message(&format!("reply-{step}")));
            Session::checkpoint(
                &mut session,
                Some(&produced),
                meta.clone(),
                Value::Null,
                no_tool_ids,
                Vec::new,
            );
            log.append(&claim_for(dir, &session), &session).unwrap();
        }

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    /// The writer keeps the previous snapshot alive, so the host ends up mutating
    /// a deep copy from `Arc::make_mut`. The copy inherits the run token, so the
    /// cursors the writer holds still describe it.
    #[test]
    fn append_cursor_survives_the_clone_arc_make_mut_hands_the_ui() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut base: TestSession = Session::new("m", "/project");
        base.push_message(user_message("a"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &base), &base).unwrap();

        let mut session = Arc::new(base);
        let held = Arc::clone(&session);
        let live = Arc::make_mut(&mut session);
        live.push_message(assistant_message("b"));
        live.insert_tool_output("t1".into(), Arc::new(Value::from("out")));
        live.set_subagent_messages("s1".into(), vec![user_message("sub")], no_tool_ids);

        log.append(&claim_for(dir, &session), &session).unwrap();

        assert_eq!(held.messages().len(), 1, "the writer's snapshot is frozen");
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    /// The corruption the epoch exists for. A rewind mints a new run, so a
    /// snapshot still in flight carries the pre-rewind messages: longer than
    /// the rewritten log, yet sharing only its head. Going by length alone
    /// would splice its tail on and leave disk holding `[a, d, c]` while the
    /// session holds `[a, b, c]`.
    #[test]
    fn stale_snapshot_after_a_rewind_is_rewritten_not_spliced() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let produced = HistorySnapshot::new(vec![
            user_message("a"),
            assistant_message("b"),
            user_message("c"),
        ]);
        let mut session: Arc<TestSession> = Arc::new(Session::new("m", "/project"));
        let meta = session.meta.clone();
        Session::checkpoint(
            &mut session,
            Some(&produced),
            meta.clone(),
            Value::Null,
            no_tool_ids,
            Vec::new,
        );
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap();

        let live = Arc::make_mut(&mut session);
        live.truncate_messages(1);
        live.push_message(user_message("d"));
        write_through(&mut log, dir, &session);

        Session::checkpoint(
            &mut session,
            Some(&produced),
            meta,
            Value::Null,
            no_tool_ids,
            Vec::new,
        );
        let path = jsonl_path(dir, session.id);
        let size_before = fs::metadata(&path).unwrap().len();
        assert!(matches!(
            log.append(&claim_for(dir, &session), &session),
            Err(SessionError::LogDiverged { .. }),
        ));
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            size_before,
            "a refused append must not have written half of itself"
        );
        drop(SessionLog::rewrite(dir, &claim_for(dir, &session), &session).unwrap());

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }
}
