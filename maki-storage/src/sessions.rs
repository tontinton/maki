//! Session persistence with append-only JSONL log format.
//!
//! Each session is stored as `{uuid}.jsonl`, one JSON record per line, beside a
//! `{uuid}.meta.json` snapshot of everything that is not the transcript, with
//! each subagent's own transcript in a file of its own under
//! `data/{uuid}/subagents/`. The format is crash-safe: on load, any trailing run of
//! unparseable lines is discarded (a partial flush may corrupt multiple trailing
//! records). `SessionLog` tracks cursor state to enable O(delta) incremental
//! saves.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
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
use crate::{StateDir, StorageError, atomic_write, now_epoch, plans};

const SESSION_VERSION: u32 = 1;
/// 3: messages write `kind` as a bare tag with `facts` beside it, records a
/// v2 reader would skip. Bump it only when an older build would lose data
/// reading the new shape. Additive changes (new fields, new block types) need
/// no bump.
const LOG_FORMAT_VERSION: u32 = 3;
/// v2 only nests `kind` differently, and messages still read that.
const OLDEST_LOG_FORMAT_VERSION: u32 = 2;
/// The refusal is all a user who rolled back across a format bump gets, so
/// it says which way to go and which format it found.
const NEWER_LOG_FORMAT: &str = "written by a newer maki, log format";
pub const SESSIONS_DIR: &str = "sessions";
/// What a session's meta snapshot is called: `<id>.meta.json`, beside the log.
const META_EXT: &str = "meta.json";
/// What a session's standing grants are called: `<id>.perm.json`, beside the
/// log. Its *existence* is the rule: a session that has it takes its grants
/// from it and from no other file, so a sandbox can protect policy without
/// protecting the transcript beside it. See [`SessionPerms`].
const PERM_EXT: &str = "perm.json";
/// Its staging name, so `with_extension` on `<id>.meta.json` yields
/// `<id>.meta.json.tmp`.
const TMP_EXT: &str = "json.tmp";
const CWD_INDEX_FILE: &str = "cwd_latest.json";
const SCAN_CACHE_FILE: &str = "scan_cache.json";
/// Printed on stderr when a transcript never reached disk. Nobody reads a
/// `warn!` in a scripted run or a status bar that is about to close, and the
/// next `-c` would quietly continue a session missing a turn.
pub const SAVE_FAILED: &str = "maki: failed to save session ";
const DEFAULT_TITLE: &str = "New session";
const MAX_TITLE_LEN: usize = 60;
const EPOCH_CHANGED: &str = "messages were rewritten";
const FILE_CHANGED_UNDERNEATH: &str = "file changed underneath";
const SUBFILES_CHANGED_UNDERNEATH: &str = "task files changed underneath";
const CURSOR_AHEAD: &str = "cursor ahead of session";
const LOG_BEHIND: &str = "log has not caught up with the session";
const LOG_LINES_FOREIGN: &str = "log lines were not written by this build";
const NO_LOG_CURSOR: &str = "nothing has written this file yet";
const LOG_BLOATED: &str = "too many appended records";
/// Meta stopped riding the log, so what is left to bound is the record count
/// itself: a load walks every line, and a torn tail costs everything after the
/// last whole record. Past this many appends, one whole-file write is cheaper.
const MAX_APPENDS: usize = 512;
/// Where a rewrite that drops turns parks the log first, as `archive/<id>/`.
const ARCHIVE_DIR: &str = "archive";
/// Beside `<seq>.jsonl`, what sealed that window.
const ARCHIVE_META_EXT: &str = "meta";
/// Where plugins keep session-scoped data, as `data/<id>/<plugin>/`, swept on
/// delete without knowing the contents, installed plugin or not.
pub const DATA_DIR: &str = "data";
/// Where a session keeps its subagent transcripts, as `data/<sid>/subagents/`:
/// one JSONL file per subagent, so a subagent that compacts rewrites its own file
/// instead of the whole session log. Out of the sessions dir itself, which
/// [`session_entries`] scans for logs. Not `task`, the name this held before:
/// `data/<id>/` is also the plugin data namespace (see
/// [`crate::paths::session_data_dir`]) and the built-in plugin is called `task`,
/// so a directory of transcripts and a directory of one plugin's data would have
/// been the same directory.
const SUBAGENTS_DIR: &str = "subagents";
const JSONL_EXT: &str = "jsonl";
/// The marker on an encoded subagent file stem. It is not part of the id
/// alphabet, so a stem without it is the tool_use id verbatim and one with it
/// is that id hex-encoded byte by byte.
const ID_ESCAPE: char = '%';
/// The longest stem [`sub_file_name`] ever mints, well under the 255 a filesystem
/// allows: a name over that fails every later save of the session, not just the
/// one that hit the long id.
const MAX_SUB_STEM: usize = 160;
/// Marks the hash that stands in for the tail of an over-long id, so a stem
/// carrying it never reads as a whole hex-encoded id.
const HASH_MARK: char = '#';
/// Hex characters of the [`fnv1a_64`] that breaks a tie between ids sharing the
/// head a capped stem can hold.
const ID_HASH_HEX: usize = 16;
/// How much of the id a capped stem can carry once the escape, the mark and the
/// hash have taken their room.
const MAX_ESCAPED_HEX: usize =
    MAX_SUB_STEM - ID_ESCAPE.len_utf8() - HASH_MARK.len_utf8() - ID_HASH_HEX;
/// The name a subagent gets when its transcript outlived its `subagents` row:
/// the transcript is the content and a row is only the index into it.
pub const FALLBACK_SUBAGENT_NAME: &str = "subagent";
/// Where [`SessionClaim`] keeps its lock files, as `locks/<id>`. Not `<id>.lock`
/// next to the log, because [`session_entries`] reads the sessions dir on every
/// scan and would wade through one lock file per session.
const LOCKS_DIR: &str = "locks";
/// A `msg` line starts with this. Matching the prefix beats parsing the log.
const MSG_PREFIX: &[u8] = br#"{"t":"msg""#;
/// An `out` line, and the `id` field the tag is always followed by. The id is
/// read out of the bytes instead of parsed, since the payload of the record is
/// the bulk of the line and a rewind scan only wants to know which calls it kept.
const OUT_PREFIX: &[u8] = br#"{"t":"out","id":""#;
/// A `frame` line, tombstone or not.
const FRAME_PREFIX: &[u8] = br#"{"t":"frame""#;
/// A frame record whose payload is null: the log's way of saying the session
/// has no frame, which an append cannot express by writing nothing.
const FRAME_TOMBSTONE: &str = r#"{"t":"frame","d":null}"#;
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
    #[error("session {id} is open in another maki process")]
    Busy { id: MakiId },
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
            Lock::acquire_retrying(&lock_path(dir, id)),
            ClaimOrigin::Existing,
        )
    }

    /// [`Self::acquire`] with the retry on the tokio timer instead of a
    /// sleeping thread.
    pub async fn acquire_async(id: MakiId, dir: &StateDir) -> Result<Self, SessionError> {
        let sessions_dir = dir.path().join(SESSIONS_DIR);
        tokio::fs::create_dir_all(&sessions_dir)
            .await
            .map_err(StorageError::from)?;
        let lock = Lock::acquire_retrying_async(lock_path(&sessions_dir, id)).await;
        Self::from_lock(id, &sessions_dir, lock, ClaimOrigin::Existing)
    }

    fn from_lock(
        id: MakiId,
        dir: &Path,
        lock: Result<Lock, LockError>,
        origin: ClaimOrigin,
    ) -> Result<Self, SessionError> {
        match lock {
            Ok(lock) => Ok(Self::new(id, dir.to_path_buf(), Some(lock), origin)),
            Err(LockError::Held { .. }) => Err(SessionError::Busy { id }),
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
        let lock = Lock::acquire(&lock_path(&sessions_dir, id));
        Self::from_lock(id, &sessions_dir, lock, ClaimOrigin::Fresh).unwrap_or_else(|e| {
            warn!(error = %e, session_id = %id, "fresh session left unprotected");
            Self::new(id, sessions_dir, None, ClaimOrigin::Fresh)
        })
    }

    /// Whether a writer holds `id` right now. Unlike [`Self::acquire`] it
    /// never waits and never takes the claim, so a reader asking is never
    /// slowed down and never gets in a writer's way.
    pub fn is_held(id: MakiId, dir: &StateDir) -> bool {
        let path = lock_path(&dir.path().join(SESSIONS_DIR), id);
        matches!(Lock::acquire_shared(&path), Err(LockError::Held { .. }))
    }

    pub fn id(&self) -> MakiId {
        self.0.id
    }

    /// The meta snapshot belonging to the log this claim writes.
    fn meta_file(&self) -> PathBuf {
        meta_file_of(&jsonl_path(&self.0.dir, self.0.id))
    }

    /// The grant file belonging to the log this claim writes.
    fn perm_file(&self) -> PathBuf {
        perm_file_of(&jsonl_path(&self.0.dir, self.0.id))
    }

    /// Writes `session` the cheapest sound way: an append while the cursor this
    /// claim keeps still describes the file, a full rewrite otherwise. A rewrite
    /// that drops turns parks finished transcripts in cold storage, which is why
    /// it takes the session as mutable. What that parking sealed is stamped back
    /// onto `session` from the cursor, since the app keeps a sealed task's
    /// transcript in its own copy and hands it here again.
    pub fn persist<M, U, T>(&self, session: &mut Session<M, U, T>) -> Result<(), SessionError>
    where
        M: Serialize + DeserializeOwned + ToolUseSource,
        U: Serialize,
        T: Serialize,
    {
        let mut cursor = self.0.cursor.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(log) = cursor.as_mut() {
            log.stamp_sealed(session);
            // A failed append rolls the file back to the last full record, so
            // the cursor still fits. Keeping it saves a second full write, the
            // last thing a failing disk needs. Only divergence makes it stale.
            match log.append(self, session) {
                Err(SessionError::LogDiverged { .. }) => {}
                appended => return appended,
            }
        }
        *cursor = None;
        *cursor = Some(SessionLog::rewrite_claimed(&self.0.dir, self, session)?);
        Ok(())
    }

    /// For writes that bypass [`Self::persist`], which leave the cursor
    /// pointing at a file that is gone.
    fn forget_cursor(&self) {
        *self.0.cursor.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Cuts the session down to its first `keep` messages, taking the log down
    /// with it by truncation rather than by rewriting it (see
    /// [`SessionLog::rewind_to`]). [`SessionClaim::rewind_log`] is the same landing
    /// for a caller that cut the transcript itself. The transcript is cut and
    /// pruned whether or not the file could follow, so a caller that only logs the
    /// failure is left with a session whose next write starts the file over:
    /// exactly what a rewind cost before truncation existed, and never a session
    /// the log disagrees with.
    pub fn rewind<M, U, T>(
        &self,
        session: &mut Session<M, U, T>,
        keep: usize,
    ) -> Result<(), SessionError>
    where
        M: Serialize + DeserializeOwned + Clone + TitleSource + ToolUseSource,
        U: Serialize + DeserializeOwned + Default,
        T: Serialize + DeserializeOwned,
    {
        self.allows(session.id)?;
        let mut cursor = self.0.cursor.lock().unwrap_or_else(PoisonError::into_inner);
        match cursor.as_mut() {
            Some(log) => log.rewind_to(&self.0.dir, session, keep, Cut::Now),
            None => {
                cut_transcript(session, keep);
                Err(SessionError::LogDiverged {
                    reason: NO_LOG_CURSOR,
                })
            }
        }
    }

    /// The log half of a rewind for a transcript the caller already cut in memory
    /// with [`Session::cut_to`]: the TUI cuts on its own thread so the screen
    /// answers at once and lets its writer take the file down afterwards, off the
    /// UI thread. `keep` says where the cut was made, which the transcript no
    /// longer says once later turns have been added to it.
    ///
    /// [`Self::rewind`] and this land the same session, so a caller that only logs
    /// a failure here is left with a session whose next write starts the file over
    /// rather than one its log disagrees with.
    pub fn rewind_log<M, U, T>(
        &self,
        session: &mut Session<M, U, T>,
        keep: usize,
    ) -> Result<(), SessionError>
    where
        M: Serialize + DeserializeOwned + Clone + TitleSource + ToolUseSource,
        U: Serialize + DeserializeOwned + Default,
        T: Serialize + DeserializeOwned,
    {
        self.allows(session.id)?;
        let mut cursor = self.0.cursor.lock().unwrap_or_else(PoisonError::into_inner);
        match cursor.as_mut() {
            Some(log) => log.rewind_to(&self.0.dir, session, keep, Cut::LogOnly),
            None => Err(SessionError::LogDiverged {
                reason: NO_LOG_CURSOR,
            }),
        }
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
        if self.lock.is_some() && !self.has_transcript() {
            let _ = fs::remove_file(lock_path(&self.dir, self.id));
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
    /// Legacy carrier of a per-session rule list. Every save writes it to
    /// `<id>.perm.json` and reads it back from there, so this only ever holds
    /// what a meta written before that split left behind, which is what lets a
    /// session that has no perm file yet keep its grants to its first save.
    /// Never written into a meta again: see [`SessionPerms`].
    #[serde(default, skip_serializing)]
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fast: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub workflow: bool,
    /// Legacy carrier of the session's yolo answer, read-only like
    /// `session_rules` above: `None` here when the session has a perm file, and
    /// what a pre-split meta held until the first save moved it. `None` also
    /// when the user never set yolo, which is what makes `--yolo` a property of
    /// the invocation rather than of the log.
    #[serde(default, skip_serializing)]
    pub yolo: Option<bool>,
    /// Background tasks the model holds a receipt for and has not read the
    /// result of. Whatever is left here on resume died with the process that
    /// ran it, and the model is told so instead of waiting forever.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_background: Vec<String>,
}

/// What a session may do without asking: the per-session "allow" answers from
/// the permission prompt and the yolo switch. `<id>.perm.json` beside the log
/// is the one owner of both.
///
/// The ownership rule is the existence of that file, not its content: a session
/// that has it takes its grants from it and from no other file, so the meta
/// snapshot and the legacy inline meta records cannot deliver any, no matter
/// which of them is newer. That is what makes the file worth protecting on its
/// own: an attacker who can rewrite the transcript cannot widen what the
/// session is allowed to do. A corrupt perm file reads as no grants rather
/// than falling back to the older formats, which is the same direction: a
/// damaged policy file must not revive what it replaced. Absence means
/// not-yet-migrated, so a pre-split session still resumes with the grants its
/// meta holds, and its first save writes this file and moves them out of the
/// meta for good.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionPerms {
    #[serde(default)]
    pub session_rules: Vec<StoredRule>,
    #[serde(default)]
    pub yolo: Option<bool>,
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
    /// Which subagent transcript references each output, present only for the
    /// ones a subagent owns (`None` owner means the main transcript). Write
    /// routing needs it and cannot look it up: see [`Self::insert_tool_output`].
    /// Never serialized: a load derives it from the file each output was read
    /// out of.
    #[serde(skip, default)]
    tool_owners: HashMap<String, String>,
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
    /// Transcripts whose file the writer still owes a rotation for, one count per
    /// replacement (see [`Self::set_subagent_messages`]). A subagent that
    /// compacted is not the main log's history, so it turns no epoch: the writer
    /// parks that one file under the archive and writes the new copy in its
    /// place. Never serialized: a load reads the active files, which are exactly
    /// what this state says.
    #[serde(skip, default)]
    sub_rotations: HashMap<String, u64>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    /// Unix seconds. Absent on subagents written before they were recorded,
    /// and `ended_at` on one killed mid-run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    /// The transcript went to `archive/<id>/subagents/` for good and the row is all
    /// the session keeps of it. Sticky under [`Session::set_subagents`], since a
    /// caller that mirrors its own task list back must not resurrect the payload
    /// by forgetting the seal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sealed: bool,
}

pub trait TitleSource {
    fn first_user_text(&self) -> Option<&str>;
}

/// The `tool_use` ids a message carries, so storage can tell which tool calls
/// a transcript still references. A tool output is only the render copy of a
/// call, so an id no message in its file names is a byte nobody can point at.
pub trait ToolUseSource {
    fn tool_use_ids(&self) -> Vec<String>;
}

/// A pasted code block bakes `\n` into a title and skews width-based padding
/// in single-line UI like the picker, so every title entry point calls this.
/// Titles reach terminals as they are (`maki session list`), and an imported
/// one may hold anything, so control characters split words too. An ESC or
/// BEL left in could write the clipboard (OSC 52) or fake a link.
pub fn normalize_title(title: &str) -> String {
    title
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn generate_title<M: TitleSource>(messages: &[M]) -> String {
    title_from(messages.iter().find_map(|m| m.first_user_text()))
}

fn title_from(text: Option<&str>) -> String {
    let Some(text) = text.map(str::trim).filter(|t| !t.is_empty()) else {
        return DEFAULT_TITLE.into();
    };
    let text = normalize_title(text);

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
    /// Read only: the inline transcript copy of a build that kept every
    /// subagent inside the session log. Each one has a file of its own now, so
    /// nothing writes this line and only a log from before the split has it.
    #[serde(rename = "sub_msg")]
    SubMsg { sub: String, d: M },
    /// Written only when the frame changes, and as a `d: null` tombstone when it
    /// is dropped: an append cannot take a record back, so the last one wins on
    /// load, null included.
    #[serde(rename = "frame")]
    Frame { d: Option<Arc<StoredFrame>> },
    #[serde(rename = "meta")]
    Meta {
        #[serde(flatten)]
        snapshot: MetaSnapshot<U>,
    },
}

/// Everything about a session that is not its transcript. It is the whole
/// content of the `<id>.meta.json` sidecar a save overwrites, and only
/// optionally a record in the log: a canonical rewrite still writes one, so an
/// archive window and an older build keep reading a self-describing file.
#[derive(Serialize, Deserialize)]
struct MetaSnapshot<U> {
    title: String,
    token_usage: U,
    updated_at: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    subagents: Vec<StoredSubagent>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    usage_by_spec: HashMap<String, StoredTokenUsage>,
    /// Rows written before spec keys. Read on load and re-keyed by
    /// `rekey_bare_usage`, never written back.
    #[serde(default, skip_serializing)]
    usage_by_model: HashMap<String, StoredTokenUsage>,
    #[serde(flatten)]
    meta: SessionMeta,
}

// -- SessionLog: append-only persistence --

/// One line of a subagent transcript file. The lines are byte-identical to the
/// log's own `msg` records, so a transcript a build only knows inline still
/// reads back whole; anything this build cannot parse is skipped, never fatal.
#[derive(Serialize, Deserialize)]
#[serde(tag = "t")]
enum SubRecord<M, T> {
    #[serde(rename = "msg")]
    Msg { d: M },
    /// The render copy of a tool call this transcript references. It rides the
    /// transcript's own file, since that is the file whose size its work moves.
    #[serde(rename = "out")]
    Out { id: String, d: T },
    #[serde(other)]
    Other,
}

/// Where a subagent's own transcript file stands, so its next append knows
/// where the tail starts and can roll a failed write back to a record boundary.
#[derive(Clone)]
struct SubFile {
    /// Message records on disk, so the count is comparable against the length
    /// of the transcript in memory. Outputs come after them and are counted by
    /// id, since a map cannot be sliced.
    msgs: usize,
    len: u64,
    outs: HashSet<String>,
}

/// A subagent's file as a canonical write composes it, and the cursor that
/// content leaves behind.
struct SubContents {
    lines: Vec<u8>,
    /// The ids its transcript names, which is the only thing that may earn an
    /// output record in this file.
    live: HashSet<String>,
    cursor: SubFile,
}

pub struct SessionLog {
    session_id: MakiId,
    /// Where this session's subagent transcripts live, as `<id>.jsonl`.
    sub_dir: PathBuf,
    /// `archive/<id>`, where a rotation parks the transcript it replaces.
    archive_dir: PathBuf,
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
    /// Output ids the main log holds. A subagent's outputs ride its own file,
    /// so each transcript keeps the matching set in [`SubFile::outs`].
    saved_outs: HashSet<String>,
    /// Per-subagent transcript file: how much of the transcript it holds and
    /// how long it is. Replaces the inline `sub_msg` records the append path
    /// used to write.
    saved_subs: HashMap<String, SubFile>,
    /// The seals this log carried out, which is the one copy of that fact every
    /// later save gets to see: the app keeps a sealed task's transcript in its own
    /// session for the live tab and hands it back at the next checkpoint, so the
    /// knowledge cannot live only on the rows it was stamped on, since those
    /// belong to a copy this log never sees again. A sealed id has no live file:
    /// the archive is the only place its bytes are, so it never joins
    /// [`Self::saved_subs`], and a file found there for one is a stray to prune.
    sealed_subs: HashSet<String>,
    /// The rotations already carried out, so one replacement rotates once and a
    /// canonical write, which brought every file up to date, owes none.
    saved_sub_rotations: HashMap<String, u64>,
    /// The meta sidecar as last written; lets a save whose meta did not change
    /// write no byte at all, and one whose draft or title moved overwrite the
    /// file instead of the log.
    saved_meta: Vec<u8>,
    /// The perm file as last written, for the same reason: the grants moved out
    /// of the meta, so a new "allow" answer is invisible to `saved_meta` and
    /// has to be noticed on its own.
    saved_perms: Vec<u8>,
    saved_frame: Option<Arc<StoredFrame>>,
}

/// `archive/<id>`, the cold store of everything this session stopped being the
/// active file of: whole logs a rewrite or a rewind replaced, and the transcripts
/// a subagent superseded with its own rotation.
fn archive_dir_in(sessions_dir: &Path, id: MakiId) -> PathBuf {
    sessions_dir.join(ARCHIVE_DIR).join(id.to_string())
}

/// What one walk of the log up to a rewind's cut answers.
struct LogCut {
    /// Where the first `msg` record past the kept ones starts, which is where the
    /// file gets cut. `None` means the log holds no message the cut would drop.
    offset: Option<u64>,
    /// The calls the `out` records before the cut render, which is what the
    /// retargeted cursor may count as written. An output of a kept call whose
    /// record sat past the cut is simply not in here, so the next append writes it
    /// again rather than leave the transcript without its render copy.
    outs: HashSet<String>,
    /// The last `frame` record before the cut: where it starts, and its bytes.
    frame: Option<(u64, Vec<u8>)>,
    /// A `msg` line that is not the bytes this build writes for the session's
    /// message in that place.
    foreign: bool,
}

/// How much of a rewind is left to do. The two halves land the same session on
/// disk and differ only in what the cursors are allowed to disagree about, so
/// [`Self::LogOnly`] takes the file down to a transcript its caller already cut
/// in memory, epoch and all.
#[derive(Clone, Copy)]
enum Cut {
    /// Cut the transcript in the caller's copy along with the log.
    Now,
    /// [`Session::cut_to`] already cut it, so only the log is behind.
    LogOnly,
}

/// One walk of the log up to the record `keep` messages end at, which is all a
/// truncating rewind needs to know. It counts `msg` records only, so an interleaved
/// output, frame or legacy record costs one prefix test, and it stops at the cut
/// instead of reading the tail the rewind drops. Every message line before the cut
/// is compared against the bytes this build writes for the session's message in
/// that place: an older build's shape, a compaction that never reached disk or a
/// turn edited in place all mean the file is not a prefix of what a rewrite would
/// write, and the caller starts it over instead of cutting it.
fn scan_log_cut<M: Serialize>(
    path: &Path,
    keep: usize,
    messages: &[M],
) -> Result<LogCut, SessionError> {
    let file = File::open(path).map_err(StorageError::from)?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut cut = LogCut {
        offset: None,
        outs: HashSet::new(),
        frame: None,
        foreign: false,
    };
    let mut at = 0u64;
    let mut kept = 0usize;
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let start = at;
        at += line.len() as u64;
        if line.starts_with(MSG_PREFIX) {
            if kept == keep {
                cut.offset = Some(start);
                break;
            }
            cut.foreign |= msg_line_bytes(&messages[kept])? != line;
            kept += 1;
        } else if line.starts_with(OUT_PREFIX) {
            if let Some(id) = quoted_after(&line, OUT_PREFIX) {
                cut.outs.insert(id);
            }
        } else if line.starts_with(FRAME_PREFIX) {
            cut.frame = Some((start, line.clone()));
        }
    }
    Ok(cut)
}

/// A `msg` line as an append writes it.
fn msg_line_bytes<M: Serialize>(msg: &M) -> Result<Vec<u8>, SessionError> {
    let mut buf = Vec::new();
    append_record(&mut buf, &LogRecord::<&M, &(), &()>::Msg { d: msg })?;
    Ok(buf)
}

/// The string `prefix` ends with an opening quote of, read out of the bytes
/// without touching the payload that follows, which for an output is the bulk of
/// the line. A field this cannot read (an escape in it, an older field order)
/// counts as absent, which costs a duplicate record on the next append and never
/// a lost one.
fn quoted_after(line: &[u8], prefix: &[u8]) -> Option<String> {
    let quoted = line.get(prefix.len() - 1..)?;
    let end = quoted[1..].iter().position(|&b| b == b'"')? + 2;
    serde_json::from_slice(&quoted[..end]).ok()
}

/// The in-memory half of a rewind, through [`Session::cut_to`].
fn cut_transcript<M, U, T>(session: &mut Session<M, U, T>, keep: usize)
where
    M: Serialize + DeserializeOwned + Clone + TitleSource + ToolUseSource,
    U: Serialize + DeserializeOwned + Default,
    T: Serialize + DeserializeOwned,
{
    session.cut_to(keep, |m| m.tool_use_ids());
}

/// Gives `from` a second name under `archive_dir` as the next `<seq>.jsonl` and
/// records what sealed it. A [`Seal::Rename`] copies nothing: what follows leaves
/// the old inode under the archive's name, and its own path stays whole until
/// then, which is what keeps [`SessionLog::rewrite`] crash-safe. A
/// [`Seal::Truncate`] cannot share an inode it is about to shrink, so it pays for
/// bytes of its own. A file that is not there sealed nothing, which is an `Ok`:
/// there is no copy at stake.
///
/// The verdict matters only to a [`Seal::Move`], the one seal that takes the
/// source with it: for that one an error here means the bytes are still exactly
/// where they were, and a caller that acted as if they were cold would end up
/// holding none. The others leave the source in place whatever happens, so for
/// them a failed archive costs a cold window and never a live record, which is
/// not worth losing a save over and stays a log line.
fn seal_window(
    from: &Path,
    archive_dir: &Path,
    sealed_by: SealedBy,
    sealed_at: u64,
    id: MakiId,
    how: Seal,
) -> Result<(), std::io::Error> {
    if !from.is_file() {
        return Ok(());
    }
    fs::create_dir_all(archive_dir).inspect_err(|e| {
        warn!(error = %e, session_id = %id, "cannot create session archive dir");
    })?;
    let next = next_archive_seq(archive_dir);
    let archive_path = archive_dir.join(format!("{next}.jsonl"));
    let sealed = match how {
        Seal::Rename => link_archive(from, &archive_path),
        Seal::Truncate => copy_archive(from, &archive_path),
        Seal::Move => move_archive(from, &archive_path),
    };
    sealed.inspect_err(|e| {
        warn!(
            error = %e,
            session_id = %id,
            "cannot archive a session file before replacing it"
        );
    })?;
    // The live file is about to be renamed or cut. If the archive's directory
    // entry is not durable by then, a crash frees the only inode holding the
    // records it drops, which is the loss this whole function exists to prevent.
    crate::sync_parent_dir(&archive_path);
    write_archive_meta(&archive_path, sealed_by, sealed_at);
    info!(
        session_id = %id,
        sealed_by = sealed_by.as_str(),
        archive = %archive_path.display(),
        "archived session file before replacing it"
    );
    Ok(())
}

/// The tasks whose work a seal may park in cold storage: the finished ones no
/// surviving message names. A call still in the main window outlived its
/// parent's compaction and keeps its file, so does one the model is still waiting
/// a receipt for, and so does one a plugin runs beside the chat, whose call is
/// never in the transcript at all. A transcript a kept transcript names is a
/// nested task of a live one, so it stays too, and the walk repeats until the set
/// stops growing.
fn live_sub_ids<M: ToolUseSource, U, T>(session: &Session<M, U, T>) -> HashSet<String> {
    live_tool_ids(session, &|m| m.tool_use_ids())
}

/// [`live_sub_ids`] with the caller's own way of reading the calls a message
/// names, for a reader that has no `ToolUseSource` to lean on: the same walk a
/// seal agrees with, whoever asks.
fn live_tool_ids<M, U, T>(
    session: &Session<M, U, T>,
    tool_ids: &impl Fn(&M) -> Vec<String>,
) -> HashSet<String> {
    let mut live: HashSet<String> = session
        .messages
        .iter()
        .flat_map(tool_ids)
        .chain(session.meta.pending_background.iter().cloned())
        .chain(
            session
                .subagents
                .iter()
                .filter(|sa| sa.plugin.is_some())
                .map(|sa| sa.tool_use_id.clone()),
        )
        .collect();
    loop {
        let grown: Vec<String> = session
            .subagent_messages
            .iter()
            .filter(|(id, _)| live.contains(id.as_str()))
            .flat_map(|(_, msgs)| msgs.iter().flat_map(tool_ids))
            .filter(|id| !live.contains(id.as_str()))
            .collect();
        if grown.is_empty() {
            return live;
        }
        live.extend(grown);
    }
}

/// The tasks whose transcript the archive already holds, by row rather than by
/// what happens to be in memory: the copy a save is made from may still carry
/// the payload, and must not write a file for it or hand it to a fork.
fn sealed_ids<M, U, T>(session: &Session<M, U, T>) -> HashSet<String> {
    session
        .subagents
        .iter()
        .filter(|sa| sa.sealed)
        .map(|sa| sa.tool_use_id.clone())
        .collect()
}

/// What one pass over the live transcripts decided. `parked` is the ids whose
/// bytes reached the archive: the rows they still have carry the marker, but a
/// row that died before this save (compaction drops it first) leaves the id
/// nowhere, and only a cursor that knows it sealed can keep the next save from
/// writing the file again. `failed` is the ids whose move did not: their live
/// file is the only copy there is, so it must outlive the prune that follows.
#[derive(Default)]
struct SubSeal {
    parked: HashSet<String>,
    failed: HashSet<String>,
}

/// Parks the finished transcripts a seal leaves behind under
/// `archive/<id>/subagents/<stem>/`, the way a subagent's own compaction parks the
/// generation it replaces, and drops them from the session: the work is done,
/// nothing in the live window names it, and a canonical rewrite would otherwise
/// carry every byte of it forward forever. The meta row stays, so the task keeps
/// its place in the list and comes back after a restart with nothing to show
/// rather than vanishing. Its outputs leave with the file that held them, as they
/// do for a transcript that was deleted.
fn seal_sub_files<M, U, T>(
    sub_dir: &Path,
    archive_dir: &Path,
    session: &mut Session<M, U, T>,
) -> SubSeal
where
    M: ToolUseSource,
{
    let live = live_sub_ids(session);
    let sealed = sealed_ids(session);
    // A seal is handed names and decides about ids, so the names this build
    // minted are mapped back to the ids behind them: an id too long for a name
    // does not decode out of it, and only the sidecar's id links such a file to
    // the row it belongs to.
    let ids_by_name: HashMap<String, String> = live
        .iter()
        .chain(sealed.iter())
        .chain(session.subagents.iter().map(|sa| &sa.tool_use_id))
        .chain(session.subagent_messages.keys())
        .map(|id| (sub_file_name(id), id.clone()))
        .collect();
    let mut seal = SubSeal::default();
    for (id, path) in sub_files(sub_dir) {
        let id = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| ids_by_name.get(name))
            .cloned()
            .unwrap_or(id);
        if live.contains(&id) {
            continue;
        }
        if sealed.contains(&id) {
            // The archive has its bytes already, so this file is a stray: leave it
            // for the prune that follows instead of paying for a second copy.
            continue;
        }
        if seal_window(
            &path,
            &sub_archive_dir(archive_dir, &id),
            session.sealed_by,
            session.updated_at,
            session.id,
            Seal::Move,
        )
        .is_err()
        {
            // A move leaves no second name behind, so on failure the live file is
            // all that is left of this task: touching neither the payload nor the
            // row keeps it live, and the next seal retries it.
            seal.failed.insert(id);
            continue;
        }
        session.subagent_messages.remove(&id);
        if let Some(row) = session.subagents.iter_mut().find(|sa| sa.tool_use_id == id) {
            row.sealed = true;
        }
        seal.parked.insert(id);
    }
    seal
}

/// Whether the sealed file keeps its own name afterwards: a rewrite renames the
/// source away, so the archive may share its inode, while a rewind cuts that same
/// file down, so the archive cannot. A retired transcript keeps neither: the
/// archive takes the file itself, since nothing else holds its bytes.
#[derive(Clone, Copy)]
enum Seal {
    Rename,
    Truncate,
    Move,
}

/// Whether `next` lacks messages `prev` holds: it is shorter, or its head
/// changed, which is where compaction puts its summary. The summary plus the
/// kept tail can be as long as the turns it replaced, so the count alone
/// misses it. Edits further in, like thinking unbound by a new frame, drop
/// nothing.
fn drops_messages<M: PartialEq>(prev: &[M], next: &[M]) -> bool {
    next.len() < prev.len() || prev.first().is_some_and(|head| next.first() != Some(head))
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
    M: Serialize + DeserializeOwned,
{
    let Ok(file) = fs::File::open(path) else {
        return false;
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut count = 0;
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return false,
            Ok(_) => {}
        }
        if !line.starts_with(MSG_PREFIX) {
            continue;
        }
        count += 1;
        if count > next.len() || (count == 1 && head_changed(&line, &next[0])) {
            return true;
        }
    }
}

/// Every headless process starts with a rewrite, so a wrong yes here would
/// copy the whole log into the archive on each run. That is why the old head is read
/// and written again the way this build writes it: a head an older build
/// wrote in another shape is still the same head. A head this build cannot
/// read gives no verdict and leaves it to the count.
fn head_changed<M>(line: &[u8], next_head: &M) -> bool
where
    M: Serialize + DeserializeOwned,
{
    let Ok(MsgLine { d: head }) = serde_json::from_slice::<MsgLine<M>>(line) else {
        return false;
    };
    serde_json::to_vec(&head).ok() != serde_json::to_vec(next_head).ok()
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
    Ok(())
}

/// The archive takes the file. A retired transcript has no second copy: the live
/// set has to stop naming it, so a `rename` within the sessions dir is what both
/// says and costs nothing. A filesystem that refuses it, with the archive dir on
/// another mount, gets a copy and then the removal.
fn move_archive(from: &Path, to: &Path) -> Result<(), std::io::Error> {
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    copy_archive(from, to)?;
    fs::remove_file(from)
}

/// The archive's own copy of the bytes, for the seal whose source outlives them.
/// Same `create_new` guard as [`link_archive`], and the same exposure: a copy cut
/// short by a crash costs the cold window its tail and never a live record.
fn copy_archive(from: &Path, to: &Path) -> Result<(), std::io::Error> {
    OpenOptions::new().write(true).create_new(true).open(to)?;
    fs::copy(from, to).inspect_err(|_| {
        let _ = fs::remove_file(to);
    })?;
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

/// The generations of one task's archive whose sidecar carries `sealed_at`,
/// oldest name first. A seal stamps a window and the transcripts it parks with
/// one time, which is the only thing linking the two. An archive from before the
/// sidecars answers by the time its file was written, which is the same second
/// the seal wrote the window's.
fn generations_sealed_at(sub_archive: &Path, sealed_at: u64) -> Vec<u64> {
    let Ok(entries) = fs::read_dir(sub_archive) else {
        return Vec::new();
    };
    let mut generations: Vec<u64> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !is_jsonl(&path) || read_archive_meta(&path).sealed_at != sealed_at {
                return None;
            }
            path.file_stem()?.to_str()?.parse().ok()
        })
        .collect();
    generations.sort_unstable();
    generations
}

/// The newest generation one task's archive holds, whatever seal parked it: the
/// highest numeric stem. A task is filed at the time of the seal that moved its
/// bytes, which is not the seal of the window it belongs to when a later save is
/// the one that retired it, so that window's own time matches nothing and this is
/// all the archive has left to answer with.
fn newest_generation(sub_archive: &Path) -> Option<u64> {
    let entries = fs::read_dir(sub_archive).ok()?;
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !is_jsonl(&path) {
                return None;
            }
            path.file_stem()?.to_str()?.parse().ok()
        })
        .max()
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
            sealed_at: file_signature(archive).map_or(0, |(_, mtime_ms)| mtime_ms / 1000),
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
        session: &mut Session<M, U, T>,
    ) -> Result<Self, SessionError>
    where
        M: Serialize + DeserializeOwned + ToolUseSource,
        U: Serialize,
        T: Serialize,
    {
        claim.forget_cursor();
        Self::rewrite_claimed(dir, claim, session)
    }

    /// [`Self::rewrite`] for [`SessionClaim::persist`], which holds the cursor
    /// it is about to replace.
    fn rewrite_claimed<M, U, T>(
        dir: &Path,
        claim: &SessionClaim,
        session: &mut Session<M, U, T>,
    ) -> Result<Self, SessionError>
    where
        M: Serialize + DeserializeOwned + ToolUseSource,
        U: Serialize,
        T: Serialize,
    {
        claim.allows(session.id)?;
        let log = Self::write_canonical(dir, session)?;
        update_cwd_index(dir, &session.cwd, session.id)?;
        Ok(log)
    }

    /// [`Self::rewrite`] without claiming the cwd index: migrating a legacy
    /// file on load must not make that session the cwd's latest. Private, so a
    /// claim is the only way in.
    fn write_canonical<M, U, T>(
        dir: &Path,
        session: &mut Session<M, U, T>,
    ) -> Result<Self, SessionError>
    where
        M: Serialize + DeserializeOwned + ToolUseSource,
        U: Serialize,
        T: Serialize,
    {
        fs::create_dir_all(dir).map_err(StorageError::from)?;
        let path = jsonl_path(dir, session.id);
        let archive_dir = archive_dir_in(dir, session.id);
        let tmp = path.with_extension("jsonl.tmp");
        let sub_dir = sub_dir_in(dir, session.id);

        // A message list without some turns the log holds would lose them, so
        // what a seal drops goes to cold storage first: the transcripts of the
        // tasks the log no longer names, and the log itself a few lines below.
        // The transcripts leave before the log is composed, so the bytes they
        // used to cost every rewrite are spent once, here, and never again.
        let dropping = log_holds_dropped_messages(&path, &session.messages);
        let mut parked = HashSet::new();
        if dropping {
            parked = seal_sub_files(&sub_dir, &archive_dir, session).parked;
        }
        let meta = meta_bytes(session)?;
        let perms = perms_bytes(session)?;

        let mut tmp_file = File::create(&tmp).map_err(StorageError::from)?;
        let (subs, main_outs) = write_full_session(&mut tmp_file, session)?;
        tmp_file.sync_data().map_err(StorageError::from)?;
        // The transcript files are brought in line before the log that also
        // carries them: a failure here leaves the old log in place.
        let saved_subs = write_sub_files(&sub_dir, subs)?;
        // Last thing before the rename: only a write that lands may archive
        // the log it replaces.
        if dropping {
            // Nothing left to do with a failed copy: the log is renamed over
            // either way, and losing the cold window beats losing the save.
            let _ = seal_window(
                &path,
                &archive_dir,
                session.sealed_by,
                session.updated_at,
                session.id,
                Seal::Rename,
            );
        }
        fs::rename(&tmp, &path).map_err(StorageError::from)?;
        crate::sync_parent_dir(&path);
        // Grants before the meta, the meta last, after the log it describes: a
        // crash between the two leaves the perm file holding what the session
        // is allowed, and the older places either still holding the same values
        // or holding none, which is what the perm file says anyway. The other
        // order could lose a migrating session's grants for good.
        write_whole_file(&perm_file_of(&path), &perms)?;
        write_whole_file(&meta_file_of(&path), &meta)?;

        if let Err(e) = remove_legacy_files(dir, session.id) {
            warn!(error = %e, "legacy session files remain after rewrite");
        }
        let file = OpenOptions::new()
            .append(true)
            .open(&path)
            .map_err(StorageError::from)?;
        let mut log = Self::cursor_from(
            dir,
            session,
            file,
            meta,
            perms,
            saved_subs,
            main_outs.into_iter().collect(),
        );
        // The rows carry this save's seals, except where the compaction that
        // orphaned the transcript had already dropped its row: then the marker
        // would land nowhere, the cursor would answer "never sealed", and the
        // next save from a copy still holding the payload would resurrect the
        // file the archive has.
        log.sealed_subs.extend(parked);
        Ok(log)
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
        M: Serialize + ToolUseSource,
        U: Serialize,
        T: Serialize,
    {
        claim.allows(session.id)?;
        self.require_same_id(session)?;
        self.ensure_appendable(session)?;

        let mut buf = Vec::new();
        let mut new_msg_count = self.saved_msg_count;
        let mut new_outs = Vec::new();

        for msg in &session.messages[self.saved_msg_count..] {
            append_record(&mut buf, &LogRecord::<&M, &U, &T>::Msg { d: msg })?;
            new_msg_count += 1;
        }

        // An output record is the render copy of a call the main log names, so
        // one no message of it names is a byte nothing can point at: the same
        // filter a canonical write applies, applied here so a dropped output
        // that outlived its drop cannot be written back into the log the drop
        // just took it out of. Built only when an output could be written,
        // which a steady-state append never has one of.
        let mut unsaved: Vec<(&String, &Arc<T>)> = session
            .tool_outputs
            .iter()
            .filter(|(id, _)| {
                !session.tool_owners.contains_key(*id) && !self.saved_outs.contains(*id)
            })
            .collect();
        if !unsaved.is_empty() {
            let named: HashSet<String> = session
                .messages
                .iter()
                .flat_map(|msg| msg.tool_use_ids())
                .collect();
            unsaved.retain(|(id, _)| named.contains(id.as_str()));
            for (id, output) in unsaved {
                append_record(
                    &mut buf,
                    &LogRecord::<&M, &U, &T>::Out {
                        id: id.clone(),
                        d: output,
                    },
                )?;
                new_outs.push(id.clone());
            }
        }

        // Subagent transcripts ride their own files, so this runs even when
        // nothing else did: a plugin task hands its history over per prompt and
        // that has to reach disk on the spot.
        self.append_sub_transcripts(session)?;

        let frame_changed = session.frame != self.saved_frame;
        if frame_changed {
            buf.extend(frame_record::<M, U, T>(session.frame.as_ref())?);
        }

        let meta = meta_bytes(session)?;
        let perms = perms_bytes(session)?;
        if buf.is_empty() && meta == self.saved_meta && perms == self.saved_perms {
            return Ok(());
        }

        if !buf.is_empty() {
            if let Err(e) = self
                .file
                .write_all(&buf)
                .and_then(|()| self.file.sync_data())
            {
                // A failed write can leave partial bytes; roll back to the last
                // record boundary so the file matches the unadvanced cursors and
                // a retry appends cleanly instead of duplicating records.
                let _ = self.file.set_len(self.saved_len);
                return Err(StorageError::from(e).into());
            }
            self.saved_len += buf.len() as u64;
            self.appends += 1;
        }
        self.saved_msg_count = new_msg_count;
        self.saved_outs.extend(new_outs);
        if frame_changed {
            self.saved_frame = session.frame.clone();
        }

        // An unchanged grant list costs no byte. A changed one lands before
        // the snapshot that no longer carries it, so a crash in between leaves
        // the file that owns the grants correct.
        if perms != self.saved_perms {
            write_whole_file(&claim.perm_file(), &perms)?;
            self.saved_perms = perms;
        }
        // The log above went first: a crash before this rename leaves the meta
        // one save stale, never a meta describing content that is not there.
        write_whole_file(&claim.meta_file(), &meta)?;
        self.saved_meta = meta;

        Ok(())
    }

    /// Appends each subagent's new tail, plus the outputs that reference it, to
    /// that subagent's own file, and advances its cursor as it goes: a
    /// transcript already written stays written even when a later one fails, so
    /// a retry adds a tail and not a duplicate. A transcript that was replaced
    /// rather than grown never gets here, since a replacement mints a rewrite
    /// and this only appends. An output whose subagent kept no transcript is
    /// left unwritten: the rewrite that dropped the transcript dropped the file.
    ///
    /// A sealed task is skipped outright, transcript in hand or not: its bytes
    /// are in the archive, and appending to its name would mint a live file the
    /// next load reads back whole, which is the seal paying for nothing.
    fn append_sub_transcripts<M: Serialize + ToolUseSource, U, T: Serialize>(
        &mut self,
        session: &Session<M, U, T>,
    ) -> Result<(), SessionError> {
        let sealed = self.sealed_of(session);
        self.rotate_subs(session, &sealed)?;

        let mut fresh_outs: HashMap<&str, Vec<&String>> = HashMap::new();
        for (out_id, sub) in &session.tool_owners {
            let written = self
                .saved_subs
                .get(sub)
                .is_some_and(|file| file.outs.contains(out_id));
            if !written
                && !sealed.contains(sub.as_str())
                && session.subagent_messages.contains_key(sub)
            {
                fresh_outs.entry(sub).or_default().push(out_id);
            }
        }
        for outs in fresh_outs.values_mut() {
            outs.sort_unstable();
        }

        let mut tails = Vec::new();
        let mut sealed_held = false;
        for (id, msgs) in &session.subagent_messages {
            if sealed.contains(id.as_str()) {
                sealed_held = true;
                continue;
            }
            let saved = self.saved_subs.get(id);
            let mut buf = Vec::new();
            for msg in &msgs[saved.map_or(0, |file| file.msgs)..] {
                append_record(&mut buf, &SubRecord::<&M, &T>::Msg { d: msg })?;
            }
            let mut outs = saved.map(|file| file.outs.clone()).unwrap_or_default();
            for out_id in fresh_outs.remove(id.as_str()).unwrap_or_default() {
                append_record(
                    &mut buf,
                    &SubRecord::<&M, &T>::Out {
                        id: out_id.clone(),
                        d: &session.tool_outputs[out_id],
                    },
                )?;
                outs.insert(out_id.clone());
            }
            if !buf.is_empty() {
                tails.push((
                    id.clone(),
                    SubFile {
                        msgs: msgs.len(),
                        len: 0,
                        outs,
                    },
                    buf,
                ));
            }
        }
        if sealed_held {
            // The session still hands over transcripts the archive has, so the
            // live dir may well hold the files some earlier save made for them:
            // the same sweep a rewrite runs, taken off the same rule.
            prune_sub_files(&self.sub_dir, &self.saved_subs)?;
        }
        if tails.is_empty() {
            return Ok(());
        }
        // A first transcript mints `data/<id>/subagents/` too, and a directory
        // entry is only durable once the directory holding it is synced.
        let fresh_dir = !self.sub_dir.exists();
        fs::create_dir_all(&self.sub_dir).map_err(StorageError::from)?;
        if fresh_dir {
            crate::sync_parent_dir(&self.sub_dir);
        }

        for (id, mut cursor, buf) in tails {
            let path = sub_file_in(&self.sub_dir, &id);
            let fresh_file = !path.exists();
            let mut file = OpenOptions::new()
                .append(true)
                .create(true)
                .open(&path)
                .map_err(StorageError::from)?;
            let saved_len = self.saved_subs.get(&id).map_or(0, |sub| sub.len);
            if let Err(e) = file.write_all(&buf).and_then(|()| file.sync_data()) {
                let _ = file.set_len(saved_len);
                return Err(StorageError::from(e).into());
            }
            if fresh_file {
                drop(file);
                crate::sync_parent_dir(&path);
            }
            cursor.len = saved_len + buf.len() as u64;
            self.saved_subs.insert(id, cursor);
        }
        Ok(())
    }

    /// Carries out the rotations the session owes (see
    /// [`Session::set_subagent_messages`]): the superseded file of each replaced
    /// transcript is parked under `archive/<id>/subagents/<stem>/` and the new copy is
    /// written whole over the active name, byte for byte the way a canonical
    /// rewrite writes it. The main log takes no byte of this. A crash between the
    /// two steps leaves the old file whole under the active name and the rotation
    /// still owed, so no session ever reads a half-rotated transcript. A sealed
    /// transcript owes a rotation to no file: the archive took the one it had, so
    /// the rotation is recorded as paid for and nothing is written.
    fn rotate_subs<M, U, T>(
        &mut self,
        session: &Session<M, U, T>,
        sealed: &HashSet<String>,
    ) -> Result<(), SessionError>
    where
        M: Serialize + ToolUseSource,
        T: Serialize,
    {
        let owed: Vec<&String> = session
            .sub_rotations
            .iter()
            .filter(|(id, owed)| self.saved_sub_rotations.get(*id) != Some(owed))
            .map(|(id, _)| id)
            .collect();
        for id in owed {
            if sealed.contains(id.as_str()) {
                self.saved_sub_rotations
                    .insert(id.clone(), session.sub_rotations[id]);
                continue;
            }
            let transcript = session.subagent_messages.get(id);
            let mut lines = Vec::new();
            let mut cursor = SubFile {
                msgs: 0,
                len: 0,
                outs: HashSet::new(),
            };
            if let Some(msgs) = transcript {
                let live: HashSet<String> = msgs.iter().flat_map(|m| m.tool_use_ids()).collect();
                for msg in msgs.iter() {
                    append_record(&mut lines, &SubRecord::<&M, &T>::Msg { d: msg })?;
                }
                let mut outs: Vec<&String> = session
                    .tool_owners
                    .iter()
                    .filter(|(out_id, owner)| owner.as_str() == id && live.contains(*out_id))
                    .map(|(out_id, _)| out_id)
                    .collect();
                outs.sort_unstable();
                for out_id in outs {
                    let Some(output) = session.tool_outputs.get(out_id) else {
                        continue;
                    };
                    append_record(
                        &mut lines,
                        &SubRecord::<&M, &T>::Out {
                            id: out_id.clone(),
                            d: output,
                        },
                    )?;
                    cursor.outs.insert(out_id.clone());
                }
                cursor.msgs = msgs.len();
            }
            let path = sub_file_in(&self.sub_dir, id);
            // A failed seal here costs the superseded generation and nothing
            // else: the whole-file write below replaces the file either way.
            let _ = seal_window(
                &path,
                &sub_archive_dir(&self.archive_dir, id),
                SealedBy::Compaction,
                session.updated_at,
                session.id,
                Seal::Rename,
            );
            fs::create_dir_all(&self.sub_dir).map_err(StorageError::from)?;
            // Even an empty transcript gets its file: the cursor tracks its
            // length, and a missing file reads as a foreign change no append may
            // follow up on.
            write_whole_file(&path, &lines)?;
            cursor.len = lines.len() as u64;
            self.saved_subs.insert(id.clone(), cursor);
            self.saved_sub_rotations
                .insert(id.clone(), session.sub_rotations[id]);
        }
        Ok(())
    }

    /// Rewind as a truncation instead of a rewrite: cut the log where the message
    /// past `keep` starts, after parking the file under `archive/<id>/` the way a
    /// dropping rewrite does. What the cut keeps stays where it is, so the cost is
    /// one walk of the retained prefix, one whole copy of the log for the archive
    /// (a truncating seal cannot share the inode it is about to `set_len`, which
    /// would cut both), the sidecar, and the transcripts the cut orphaned, whose
    /// files move to the archive with it.
    ///
    /// The cut is sound only while the log's records are the ones this build wrote
    /// for this transcript, which is what [`Self::ensure_appendable`] plus a
    /// byte-for-byte look at every message line before the cut answers. Anything
    /// else refuses with [`SessionError::LogDiverged`]: a file the writer has not
    /// caught up with, or lines an older build wrote. The transcript in memory is
    /// cut and pruned either way, so the session never holds a history its log has
    /// not been told about and the caller's next write starts the file over, which
    /// is what a rewind cost before this existed.
    fn rewind_to<M, U, T>(
        &mut self,
        dir: &Path,
        session: &mut Session<M, U, T>,
        keep: usize,
        scope: Cut,
    ) -> Result<(), SessionError>
    where
        M: Serialize + DeserializeOwned + Clone + TitleSource + ToolUseSource,
        U: Serialize + DeserializeOwned + Default,
        T: Serialize + DeserializeOwned,
    {
        let cuts_transcript = matches!(scope, Cut::Now);
        self.stamp_sealed(session);
        let cut = match self.scan_for_rewind(dir, session, keep, scope) {
            Ok(cut) => cut,
            Err(e) => {
                if cuts_transcript {
                    cut_transcript(session, keep);
                }
                return Err(e);
            }
        };
        if cuts_transcript {
            cut_transcript(session, keep);
        }
        let offset = cut.offset.unwrap_or_default();
        let path = jsonl_path(dir, session.id);
        // Before the cut, so a failure here costs the cold window and not the
        // save: the rewrite that follows carries the kept turns again whatever
        // happens to this copy.
        let _ = seal_window(
            &path,
            &archive_dir_in(dir, session.id),
            SealedBy::Rewind,
            session.updated_at,
            session.id,
            Seal::Truncate,
        );
        self.file
            .set_len(offset)
            .and_then(|()| self.file.sync_data())
            .map_err(StorageError::from)?;

        // The frame record of a rewound session is usually past the cut, so it
        // goes back at the new end: what the last frame line says is the state,
        // and a session without one says so with a tombstone rather than by a
        // record that was cut and never replaced.
        let line = frame_record::<M, U, T>(session.frame.as_ref())?;
        let kept_frame = cut
            .frame
            .as_ref()
            .is_some_and(|(_, written)| *written == line);
        if !kept_frame && (session.frame.is_some() || cut.frame.is_some()) {
            self.file
                .write_all(&line)
                .and_then(|()| self.file.sync_data())
                .map_err(StorageError::from)?;
        }

        self.saved_len = self.file.metadata().map_err(StorageError::from)?.len();
        self.saved_msg_count = keep;
        self.saved_outs = cut.outs;
        self.saved_frame = session.frame.clone();
        self.saved_epoch = session.epoch;
        self.saved_rewrites = session.rewrites;
        self.appends = 0;
        // A transcript the cut orphaned is history like the turns that dropped it,
        // so its file joins the archive rather than going with the cut. Its row
        // leaves with `prune_orphans`, while one that stayed behind because its
        // task is a plugin's, or the model still awaits it, keeps its place in the
        // list along with its file. A transcript whose move failed is neither:
        // the live file is the only copy of it, so `saved_subs` keeps its cursor
        // and the prune below leaves the file alone, cut transcript and row
        // notwithstanding. A load then reads it back as a task with a transcript
        // and no row, which is a cold-looking task, not a lost one.
        let seal = seal_sub_files(&self.sub_dir, &self.archive_dir, session);
        self.remember_sealed(session);
        self.sealed_subs.extend(seal.parked);
        self.saved_subs
            .retain(|id, _| session.subagent_messages.contains_key(id) || seal.failed.contains(id));
        prune_sub_files(&self.sub_dir, &self.saved_subs)?;
        self.saved_sub_rotations = session.sub_rotations.clone();
        let meta = meta_bytes(session)?;
        let perms = perms_bytes(session)?;
        write_whole_file(&perm_file_of(&path), &perms)?;
        write_whole_file(&meta_file_of(&path), &meta)?;
        self.saved_perms = perms;
        self.saved_meta = meta;
        Ok(())
    }

    /// Everything a truncating rewind decides before it touches the file: that
    /// the log's own message lines are this build's, its transcripts are in files
    /// a cut can prune, and there is a place to cut. For [`Cut::Now`] also that the
    /// cursors still describe the transcript and the writer already holds every
    /// message the session has; for [`Cut::LogOnly`] those two moved on purpose.
    fn scan_for_rewind<M, U, T>(
        &self,
        dir: &Path,
        session: &Session<M, U, T>,
        keep: usize,
        scope: Cut,
    ) -> Result<LogCut, SessionError>
    where
        M: Serialize + DeserializeOwned,
    {
        match scope {
            Cut::Now => {
                self.ensure_appendable(session)?;
                if self.saved_msg_count != session.messages.len() {
                    return Err(SessionError::LogDiverged { reason: LOG_BEHIND });
                }
            }
            // The cut in hand minted the epoch, counted a rewrite and shortened the
            // transcript on purpose, so none of that may stop the file from
            // following it. What still has to hold is that the cursors describe the
            // file under them, and that the log holds messages the cut dropped,
            // which is what there is to cut. The byte-for-byte look at every line
            // the cut keeps is what says the transcript in hand is that prefix.
            Cut::LogOnly => {
                self.ensure_underneath()?;
                if self.saved_msg_count <= keep {
                    return Err(SessionError::LogDiverged { reason: LOG_BEHIND });
                }
            }
        }
        let cut = scan_log_cut(&jsonl_path(dir, session.id), keep, &session.messages)?;
        if cut.foreign {
            return Err(SessionError::LogDiverged {
                reason: LOG_LINES_FOREIGN,
            });
        }
        cut.offset
            .ok_or(SessionError::LogDiverged { reason: LOG_BEHIND })?;
        Ok(cut)
    }

    /// The cursors a canonical write leaves behind: the records that file now
    /// holds. An output the rewrite left out for want of a reference stays
    /// unsaved, so it lands the moment a message names its call again instead of
    /// being assumed stored where it was never written.
    fn cursor_from<M, U, T>(
        dir: &Path,
        session: &Session<M, U, T>,
        file: File,
        saved_meta: Vec<u8>,
        saved_perms: Vec<u8>,
        saved_subs: HashMap<String, SubFile>,
        saved_outs: HashSet<String>,
    ) -> Self {
        let saved_len = file.metadata().map(|m| m.len()).unwrap_or_default();
        Self {
            session_id: session.id,
            sub_dir: sub_dir_in(dir, session.id),
            archive_dir: archive_dir_in(dir, session.id),
            file,
            saved_epoch: session.epoch,
            saved_rewrites: session.rewrites,
            saved_len,
            saved_msg_count: session.messages.len(),
            appends: 0,
            saved_outs,
            saved_subs,
            sealed_subs: sealed_ids(session),
            saved_sub_rotations: session.sub_rotations.clone(),
            saved_meta,
            saved_perms,
            saved_frame: session.frame.clone(),
        }
    }

    /// Restores the seals this log carried out onto the rows of a copy that
    /// never learned of them: the meta this save writes keeps saying `sealed`,
    /// and the transcript that copy still holds for its own live tab is skipped
    /// instead of written back as a file the archive already holds.
    fn stamp_sealed<M, U, T>(&self, session: &mut Session<M, U, T>) {
        if self.sealed_subs.is_empty() {
            return;
        }
        for row in &mut session.subagents {
            if self.sealed_subs.contains(&row.tool_use_id) {
                row.sealed = true;
            }
        }
    }

    /// The tasks whose bytes the archive holds: what the session's rows say, plus
    /// what this log sealed and the copy in hand forgot.
    fn sealed_of<M, U, T>(&self, session: &Session<M, U, T>) -> HashSet<String> {
        let mut sealed = sealed_ids(session);
        sealed.extend(self.sealed_subs.iter().cloned());
        sealed
    }

    /// Takes on the seals a save stamped onto the session it wrote, so the next
    /// one, arriving from a copy that knows nothing of them, is stamped back.
    fn remember_sealed<M, U, T>(&mut self, session: &Session<M, U, T>) {
        self.sealed_subs.extend(sealed_ids(session));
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
        if session.epoch != self.saved_epoch || session.rewrites != self.saved_rewrites {
            return Err(SessionError::LogDiverged {
                reason: EPOCH_CHANGED,
            });
        }
        self.ensure_underneath()?;
        // Nothing shrinks a session without minting a new epoch, so this should
        // never fire. It stays because the slices in `append` would panic instead
        // of corrupting if it ever does.
        if self.cursor_ahead(session) {
            return Err(SessionError::LogDiverged {
                reason: CURSOR_AHEAD,
            });
        }
        Ok(())
    }

    /// Ok while the file under the cursors is still the one they describe and
    /// starting it over is not yet cheaper than appending to it. Says nothing
    /// about the transcript in hand: a rewind of a cut the caller already made
    /// asks this question and no more.
    fn ensure_underneath(&self) -> Result<(), SessionError> {
        let len = self.file.metadata().map_err(StorageError::from)?.len();
        let reason = if len != self.saved_len {
            FILE_CHANGED_UNDERNEATH
        } else if self.sub_files_changed() {
            SUBFILES_CHANGED_UNDERNEATH
        } else if self.appends >= MAX_APPENDS {
            LOG_BLOATED
        } else {
            return Ok(());
        };
        Err(SessionError::LogDiverged { reason })
    }

    fn cursor_ahead<M, U, T>(&self, session: &Session<M, U, T>) -> bool {
        let main_shrunk = self.saved_msg_count > session.messages.len()
            || self
                .saved_outs
                .iter()
                .any(|id| !session.tool_outputs.contains_key(id));
        main_shrunk
            || self.saved_subs.iter().any(|(sub, saved)| {
                !self.rotates(session, sub)
                    && (saved
                        .outs
                        .iter()
                        .any(|id| !session.tool_outputs.contains_key(id))
                        || session
                            .subagent_messages
                            .get(sub)
                            .is_none_or(|msgs| saved.msgs > msgs.len()))
            })
    }

    /// A transcript the session says is shorter or rewritten is a foreign change
    /// only until its rotation is owed: from there on the shorter copy in memory
    /// is the point, and [`Self::rotate_subs`] is what makes the file agree.
    fn rotates<M, U, T>(&self, session: &Session<M, U, T>, id: &str) -> bool {
        session.sub_rotations.get(id) != self.saved_sub_rotations.get(id)
    }

    /// A transcript file somebody truncated or replaced cannot take an append:
    /// its tail would land on bytes the session has no record of.
    fn sub_files_changed(&self) -> bool {
        self.saved_subs.iter().any(|(id, saved)| {
            let Ok(meta) = fs::metadata(sub_file_in(&self.sub_dir, id)) else {
                return true;
            };
            meta.len() != saved.len
        })
    }
}

/// The `frame` line for this state of the frame. A dropped frame gets the
/// tombstone bytes, which are exactly what serializing the record with a null
/// payload gives, so an append always has something to write.
fn frame_record<M, U, T>(frame: Option<&Arc<StoredFrame>>) -> Result<Vec<u8>, SessionError>
where
    M: Serialize,
    U: Serialize,
    T: Serialize,
{
    let Some(frame) = frame else {
        return Ok(format!("{FRAME_TOMBSTONE}\n").into_bytes());
    };
    let mut buf = Vec::new();
    append_record(
        &mut buf,
        &LogRecord::<M, U, T>::Frame {
            d: Some(Arc::clone(frame)),
        },
    )?;
    Ok(buf)
}

fn snapshot_of<M, U, T>(session: &Session<M, U, T>) -> MetaSnapshot<&U> {
    MetaSnapshot {
        title: session.title.clone(),
        token_usage: &session.token_usage,
        updated_at: session.updated_at,
        subagents: session.subagents.clone(),
        usage_by_spec: session.usage_by_spec.clone(),
        usage_by_model: HashMap::new(),
        meta: session.meta.clone(),
    }
}

/// The sidecar's whole content for this state of the session. Serialized once
/// per save: both the cursor's comparison and the bytes on disk come from it.
fn meta_bytes<M, U: Serialize, T>(session: &Session<M, U, T>) -> Result<Vec<u8>, SessionError> {
    Ok(serde_json::to_vec(&snapshot_of(session)).map_err(StorageError::from)?)
}

/// The inline `meta` record, which only a canonical rewrite still writes.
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
            snapshot: snapshot_of(session),
        },
    )?;
    Ok(buf)
}

/// `<id>.meta.json`, the snapshot beside the log it describes.
fn meta_file_of(log: &Path) -> PathBuf {
    log.with_extension(META_EXT)
}

/// `<id>.perm.json`, the grants beside the log. Written by every save that
/// writes the meta sidecar, and read back in preference to it.
fn perm_file_of(log: &Path) -> PathBuf {
    log.with_extension(PERM_EXT)
}

/// The perm file's content for this state of the session. The two values ride
/// the session's meta on the way here, which is what lets a pre-split session
/// migrate: its load filled them from the older formats.
fn perms_bytes<M, U, T>(session: &Session<M, U, T>) -> Result<Vec<u8>, SessionError> {
    let perms = SessionPerms {
        session_rules: session.meta.session_rules.clone(),
        yolo: session.meta.yolo,
    };
    Ok(serde_json::to_vec(&perms).map_err(StorageError::from)?)
}

/// Writes a whole file the way a reader has to meet it: temp file in the same
/// directory, fsync, rename, fsync the directory. Used for the meta sidecar, the
/// grant file and a subagent transcript, all of which a rewrite replaces
/// wholesale.
fn write_whole_file(path: &Path, data: &[u8]) -> Result<(), StorageError> {
    let tmp = path.with_extension(TMP_EXT);
    let mut file = File::create(&tmp).map_err(StorageError::from)?;
    file.write_all(data).map_err(StorageError::from)?;
    file.sync_data().map_err(StorageError::from)?;
    drop(file);
    fs::rename(&tmp, path).map_err(StorageError::from)?;
    crate::sync_parent_dir(path);
    Ok(())
}

/// The whole session as one canonical log, plus each subagent's transcript and
/// the outputs it references as the lines of its own file. A transcript lives
/// only in that file: the log carries no copy of it, so the size of a task costs
/// the main log no byte at all.
///
/// An output is written only where a message of the same file names its call:
/// the record is that call's render copy, and a call no transcript holds is
/// nothing to render. That is what makes a rewind or a compaction of one scope
/// cost no bytes in another's file.
fn write_full_session<M, U, T>(
    file: &mut File,
    session: &Session<M, U, T>,
) -> Result<(HashMap<String, SubContents>, Vec<String>), SessionError>
where
    M: Serialize + ToolUseSource,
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
    let mut live: HashSet<String> = HashSet::new();
    for msg in session.messages.iter() {
        append_record(&mut buf, &LogRecord::<&M, &U, &T>::Msg { d: msg })?;
        live.extend(msg.tool_use_ids());
    }
    let mut subs: HashMap<String, SubContents> = HashMap::new();
    let sealed = sealed_ids(session);
    for (sub_id, msgs) in &session.subagent_messages {
        // The archive holds this transcript, so composing a file for it would
        // resurrect every byte of it under a name the next load reads. Leaving it
        // out of `subs` is also what has its stray file swept by the save's prune.
        if sealed.contains(sub_id.as_str()) {
            continue;
        }
        let mut lines = Vec::new();
        let mut referenced = HashSet::new();
        for msg in msgs.iter() {
            append_record(&mut lines, &SubRecord::<&M, &T>::Msg { d: msg })?;
            referenced.extend(msg.tool_use_ids());
        }
        subs.insert(
            sub_id.clone(),
            SubContents {
                lines,
                live: referenced,
                cursor: SubFile {
                    msgs: msgs.len(),
                    len: 0,
                    outs: HashSet::new(),
                },
            },
        );
    }
    // Sorted, so a rewrite of an unchanged transcript writes the same bytes and
    // leaves that file's mtime alone.
    let mut ids: Vec<&String> = session.tool_outputs.keys().collect();
    ids.sort_unstable();
    let mut main_outs = Vec::new();
    for id in ids {
        let output = &session.tool_outputs[id];
        match session.tool_owners.get(id) {
            None => {
                if live.contains(id) {
                    append_record(
                        &mut buf,
                        &LogRecord::<&M, &U, &T>::Out {
                            id: id.clone(),
                            d: output,
                        },
                    )?;
                    main_outs.push(id.clone());
                }
            }
            Some(sub) => {
                let Some(contents) = subs.get_mut(sub) else {
                    continue;
                };
                if contents.live.contains(id) {
                    append_record(
                        &mut contents.lines,
                        &SubRecord::<&M, &T>::Out {
                            id: id.clone(),
                            d: output,
                        },
                    )?;
                    contents.cursor.outs.insert(id.clone());
                }
            }
        }
    }
    if let Some(frame) = &session.frame {
        buf.extend(frame_record::<M, U, T>(Some(frame))?);
    }
    buf.extend_from_slice(&meta_record(session)?);
    file.write_all(&buf).map_err(StorageError::from)?;
    Ok((subs, main_outs))
}

/// `data/<sid>/subagents`, where a session's subagent transcripts live. That
/// name is taken out of the plugin data namespace (`data/<sid>/<plugin>/`, built
/// by [`crate::paths::session_data_dir`]), so no plugin may keep data under it.
fn sub_dir_in(sessions_dir: &Path, id: MakiId) -> PathBuf {
    sessions_dir
        .join(DATA_DIR)
        .join(id.to_string())
        .join(SUBAGENTS_DIR)
}

/// A tool_use id as a file name. The id alphabet is the lowercase one, so an id
/// in it passes through untouched and anything else is hex-encoded whole behind
/// [`ID_ESCAPE`], which keeps the name valid and the stem reversible.
///
/// Uppercase escapes rather than passing through, because a case-insensitive
/// filesystem (the default on macOS and Windows) would otherwise merge
/// `TaskA.jsonl` and `taska.jsonl` into one transcript of two tasks. The stem is
/// also capped: an id long enough to hex out of it gets the encoded head of the
/// id plus a hash of the whole thing, which keeps names short enough for any
/// filesystem and keeps two ids from sharing a name.
///
/// The capped form does not decode back to the id it came from: it stands for
/// itself. That is enough for the live set, which goes from an id to its name and
/// never the other way, and for a listing, which needs one name to be one id's
/// name and nothing more: a row keys its transcript by the id the sidecar holds.
/// A reload therefore hands such a transcript the id its name spells, and a
/// session resumed that way keeps the bytes and grows one extra row.
fn sub_file_name(id: &str) -> String {
    let plain = id.len() <= MAX_SUB_STEM
        && !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    let encoded = match plain {
        true => return format!("{id}.{JSONL_EXT}"),
        false => id.bytes().map(|b| format!("{b:02x}")).collect::<String>(),
    };
    if encoded.len() <= MAX_ESCAPED_HEX {
        return format!("{ID_ESCAPE}{encoded}.{JSONL_EXT}");
    }
    format!(
        "{ID_ESCAPE}{}{HASH_MARK}{:016x}.{JSONL_EXT}",
        &encoded[..MAX_ESCAPED_HEX],
        fnv1a_64(id.as_bytes()),
    )
}

/// The 64-bit FNV-1a, inline and non-cryptographic: enough to keep two long ids
/// out of one file name, and it needs no dependency and no seeding.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// [`sub_file_name`] backwards, for a stem read back off disk. A name this
/// build did not write is taken for the id it spells.
fn sub_id_of_stem(stem: &str) -> String {
    fn hex_bytes(hex: &str) -> Option<Vec<u8>> {
        let (pairs, remainder) = hex.as_bytes().as_chunks::<2>();
        if !remainder.is_empty() {
            return None;
        }
        pairs
            .iter()
            .map(|pair| {
                let hex = str::from_utf8(pair).ok()?;
                u8::from_str_radix(hex, 16).ok()
            })
            .collect()
    }

    match stem.strip_prefix(ID_ESCAPE).and_then(hex_bytes) {
        Some(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        None => stem.to_owned(),
    }
}

fn sub_file_in(sub_dir: &Path, id: &str) -> PathBuf {
    sub_dir.join(sub_file_name(id))
}

/// `archive/<id>/subagents/<stem>`, where one subagent's superseded transcripts pile
/// up. The name mirrors the active file's stem, so a rotation's generations sit
/// beside each other and never mix with the active files a load reads.
fn sub_archive_dir(archive_dir: &Path, id: &str) -> PathBuf {
    let name = sub_file_name(id);
    archive_dir
        .join(SUBAGENTS_DIR)
        .join(Path::new(&name).file_stem().unwrap_or_default())
}

/// The file holding one subagent's transcript and its tool outputs. The layout
/// is this module's business, so a caller that has to read a task's own bytes
/// asks here instead of assembling the path from a guess.
pub fn sub_transcript_path(session: MakiId, dir: &StateDir, tool_use_id: &str) -> PathBuf {
    sub_file_in(
        &sub_dir_in(&dir.path().join(SESSIONS_DIR), session),
        tool_use_id,
    )
}

/// Brings the transcript files in line with a canonical log: content that is
/// already there is left alone (so an unchanged subagent's file keeps its
/// mtime), everything else goes through a rename, and a transcript the session
/// no longer has loses its file, and with it the outputs of its own calls.
fn write_sub_files(
    sub_dir: &Path,
    subs: HashMap<String, SubContents>,
) -> Result<HashMap<String, SubFile>, SessionError> {
    if subs.values().any(|contents| !contents.lines.is_empty()) {
        // Same reason as in [`SessionLog::append_sub_transcripts`]: the dir this
        // mints has to reach disk with its first file inside it.
        let fresh = !sub_dir.exists();
        fs::create_dir_all(sub_dir).map_err(StorageError::from)?;
        if fresh {
            crate::sync_parent_dir(sub_dir);
        }
    }
    let mut saved = HashMap::new();
    for (id, contents) in subs {
        let path = sub_file_in(sub_dir, &id);
        if contents.lines.is_empty() {
            try_remove(&path)?;
            continue;
        }
        // Only a file of the same length can already be these bytes, so a
        // transcript that grew or shrank is rewritten without being read: this
        // runs on every canonical write, including the first after a resume.
        let unchanged = fs::metadata(&path).is_ok_and(|meta| {
            meta.len() == contents.lines.len() as u64
                && fs::read(&path).is_ok_and(|on_disk| on_disk == contents.lines)
        });
        if !unchanged {
            write_whole_file(&path, &contents.lines)?;
        }
        saved.insert(
            id,
            SubFile {
                len: contents.lines.len() as u64,
                ..contents.cursor
            },
        );
    }
    if let Err(e) = prune_sub_files(sub_dir, &saved) {
        warn!(
            error = %e,
            dir = %sub_dir.display(),
            "subagent transcript files remain after rewrite"
        );
    }
    Ok(saved)
}

/// Every transcript file of a session, by the id its name spells. A directory
/// that is not there holds nothing.
fn sub_files(sub_dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = fs::read_dir(sub_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != JSONL_EXT) {
                return None;
            }
            Some((sub_id_of_stem(path.file_stem()?.to_str()?), path))
        })
        .collect()
}

/// Drops the files of subagents the session no longer holds. The listing is the
/// only way to find them: an id the session forgot has nothing left to name its
/// file with. A seal moved the ones that still held finished work first, so what
/// is left here is a transcript that was deleted or never written.
///
/// The comparison runs on names and not on the ids they spell, because
/// [`sub_file_name`] is lossy for an id too long for a name: matched by id, the
/// file such a transcript owns would be pruned by the very save that wrote it.
fn prune_sub_files(sub_dir: &Path, saved: &HashMap<String, SubFile>) -> Result<(), StorageError> {
    let kept: HashSet<String> = saved.keys().map(|id| sub_file_name(id)).collect();
    for (_, path) in sub_files(sub_dir) {
        let this_session = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| kept.contains(name));
        if !this_session {
            try_remove(&path)?;
        }
    }
    Ok(())
}

fn append_record<R: Serialize>(buf: &mut Vec<u8>, record: &R) -> Result<(), SessionError> {
    serde_json::to_writer(&mut *buf, record).map_err(StorageError::from)?;
    buf.push(b'\n');
    Ok(())
}

/// Tag-only probe used to classify a line that failed the strict `LogRecord`
/// parse: distinguishes a header with a bad id from a genuinely unknown record.
#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
enum RawTag {
    Header {
        id: String,
    },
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

fn load_jsonl<M, U, T>(data: &[u8], display_path: &str) -> Result<Session<M, U, T>, SessionError>
where
    M: DeserializeOwned + ToolUseSource,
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

    for line in data.split(|&b| b == b'\n') {
        line_count += 1;
        if line.is_empty() {
            continue;
        }
        let record: LogRecord<M, U, T> = match serde_json::from_slice(line) {
            Ok(r) => r,
            Err(e) => {
                if !got_header
                    && let Ok(RawTag::Header { id: raw_id }) = serde_json::from_slice(line)
                    && let Err(source) = raw_id.parse::<MakiId>()
                {
                    return Err(SessionError::CorruptHeaderId {
                        path: display_path.to_string(),
                        raw_id,
                        source,
                    });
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
            LogRecord::Frame { d } => frame = d,
            LogRecord::Meta { snapshot } => {
                title = snapshot.title;
                token_usage = snapshot.token_usage;
                updated_at = snapshot.updated_at;
                subagents = snapshot.subagents;
                usage_by_spec = snapshot.usage_by_spec;
                usage_by_model = snapshot.usage_by_model;
                meta = snapshot.meta;
            }
        }
    }

    // Not `NotFound`: the file is there and this is the user's only copy of
    // whatever is in it. A caller that creates a session when nothing was ever
    // written must not take this for an empty slot.
    let id = id.ok_or_else(|| SessionError::MissingHeader {
        path: display_path.to_string(),
    })?;

    // An output record is only the render copy of a call one of this file's own
    // messages names, so one no message names is a byte nothing can point at: a
    // turn a rewind or a compaction dropped, or a run that died before its
    // transcript landed. The inline `sub_msg` copy also speaks for an output,
    // since a log this build did not split carries the outputs of a subagent's
    // calls inline: those load as that subagent's own, which is where the next
    // rewrite writes them.
    let mut live: HashSet<String> = messages.iter().flat_map(|m| m.tool_use_ids()).collect();
    let mut tool_owners: HashMap<String, String> = HashMap::new();
    for (sub, msgs) in &subagent_messages {
        for id in msgs.iter().flat_map(|m| m.tool_use_ids()) {
            live.insert(id.clone());
            tool_owners.insert(id, sub.clone());
        }
    }
    tool_outputs.retain(|id, _| live.contains(id));
    tool_owners.retain(|id, _| tool_outputs.contains_key(id));

    rekey_bare_usage(&model, &mut usage_by_spec, usage_by_model);

    Ok(Session {
        version: SESSION_VERSION,
        id,
        title,
        cwd,
        model,
        messages: Arc::new(messages),
        token_usage,
        tool_outputs,
        tool_owners,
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
        sub_rotations: HashMap::new(),
    })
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
fn migrate_legacy<M, U, T>(dir: &Path, session: &mut Session<M, U, T>, held: Option<&SessionClaim>)
where
    M: Serialize + DeserializeOwned + ToolUseSource,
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
        .and_then(|()| SessionLog::write_canonical(dir, session).map(drop))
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

#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
enum ScanRecord {
    Meta {
        title: String,
        updated_at: u64,
    },
    #[serde(other)]
    Other,
}

/// Cached scan result for one session file, keyed by file name and validated
/// by the (size, mtime) of the log *and* of its meta sidecar: a meta-only save
/// touches no byte of the log. Stale entries are rescanned, deleted files
/// pruned. `header: None` marks files that failed to scan (wrong version,
/// foreign format), so they are not re-read on every list either.
#[derive(Serialize, Deserialize)]
struct ScanCacheEntry {
    size: u64,
    mtime_ms: u64,
    #[serde(default)]
    meta_sig: Option<(u64, u64)>,
    header: Option<ScannedHeader>,
}

/// The two fields a picker scan needs out of a meta snapshot, so a scan never
/// pays for the draft and the per-model usage sitting next to them.
#[derive(Deserialize)]
struct MetaSummary {
    title: String,
    updated_at: u64,
}

#[derive(Serialize, Deserialize)]
struct ScannedHeader {
    id: MakiId,
    cwd: String,
    title: String,
    updated_at: u64,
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
        let meta_sig = file_signature(&meta_file_of(&path));
        let entry = match cache.remove(name) {
            Some(e) if e.size == size && e.mtime_ms == mtime_ms && e.meta_sig == meta_sig => e,
            _ => {
                dirty = true;
                ScanCacheEntry {
                    size,
                    mtime_ms,
                    meta_sig,
                    header: scan_jsonl_header(&path),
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

fn scan_jsonl_header(path: &Path) -> Option<ScannedHeader> {
    let mut file = File::open(path).ok()?;
    let header: JsonlHeader = {
        let mut reader = BufReader::new(&file);
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        serde_json::from_str(line.trim_end()).ok()?
    };
    check_log_format(header.v).ok()?;

    let (title, updated_at) = fresher_meta(read_meta_summary(path), read_last_meta(&mut file))
        .unwrap_or_else(|| (DEFAULT_TITLE.to_string(), 0));

    Some(ScannedHeader {
        id: header.id,
        cwd: header.cwd,
        title,
        updated_at,
    })
}

/// Title and recency from the sidecar, which speaks for the session only where
/// it is at least as fresh as the log's own meta (see [`apply_meta_file`]).
/// `None` when there is none (a session only a legacy build ever wrote) or it
/// no longer parses, which is when the log's own trailing meta record speaks.
fn read_meta_summary(log: &Path) -> Option<(String, u64)> {
    let data = fs::read(meta_file_of(log)).ok()?;
    let summary: MetaSummary = serde_json::from_slice(&data).ok()?;
    Some((summary.title, summary.updated_at))
}

/// Which snapshot of one session speaks for it: the greater `updated_at`, a tie
/// to the sidecar. That is the single-build case, where both were written from
/// one snapshot and are the same bytes. See [`apply_meta_file`] for the reason
/// neither of them may simply win.
fn fresher_meta(
    sidecar: Option<(String, u64)>,
    inline: Option<(String, u64)>,
) -> Option<(String, u64)> {
    match (sidecar, inline) {
        (Some(sidecar), Some(inline)) if inline.1 > sidecar.1 => Some(inline),
        (sidecar @ Some(_), _) => sidecar,
        (None, inline) => inline,
    }
}

fn read_last_meta(file: &mut File) -> Option<(String, u64)> {
    let len = file.seek(SeekFrom::End(0)).ok()?;
    let mut tail = TAIL_BUF.min(len);
    loop {
        file.seek(SeekFrom::End(-(tail as i64))).ok()?;
        let mut buf = vec![0u8; tail as usize];
        file.read_exact(&mut buf).ok()?;

        let content = buf.strip_suffix(b"\n").unwrap_or(&buf);
        if let Some(nl) = content.iter().rposition(|&b| b == b'\n') {
            let last_line = &content[nl + 1..];
            if let Ok(ScanRecord::Meta { title, updated_at }) = serde_json::from_slice(last_line) {
                return Some((title, updated_at));
            }
            return None;
        }

        if tail >= len {
            return None;
        }
        tail = (tail * 2).min(len);
    }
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

fn load_session_at<M, U, T>(path: &Path) -> Result<Session<M, U, T>, SessionError>
where
    M: DeserializeOwned + ToolUseSource,
    U: DeserializeOwned + Default,
    T: DeserializeOwned,
{
    let data = fs::read(path).map_err(StorageError::from)?;
    let _intern = crate::intern::Scope::enter();
    let mut session: Session<M, U, T> = load_jsonl(&data, &path.display().to_string())?;
    apply_meta_file(&mut session, path);
    apply_perm_file(&mut session, path);
    session.title = normalize_title(&session.title);
    Ok(session)
}

/// The live session behind a log: its records, its meta sidecar, and the
/// subagent transcripts it keeps in files beside it. An archive window is read
/// with [`load_session_at`] instead, because it carries those transcripts inline
/// and the live files have moved on since it was sealed.
fn load_live_session<M, U, T>(dir: &Path, path: &Path) -> Result<Session<M, U, T>, SessionError>
where
    M: DeserializeOwned + ToolUseSource + PartialEq,
    U: DeserializeOwned + Default,
    T: DeserializeOwned,
{
    let mut session = load_session_at(path)?;
    let sub_dir = sub_dir_in(dir, session.id);
    apply_sub_files(&mut session, &sub_dir);
    Ok(session)
}

/// A transcript file wins over the log's inline copy of the same subagent, the
/// way the meta sidecar does: only a log from before the split carries inline
/// records, and the file is the copy this build writes and appends to, so it wins
/// whole and its outputs come with it. One exception: a build that predates the
/// split appended inline records for a task that already had a file, because its
/// own load saw no files to append to, so the inline copy can be the file *plus*
/// a tail the files never got. Where one list is the prefix of the other that
/// tail is history this build has not lost yet, so the longer copy is the one
/// kept, and the next canonical write composes it back into the file. Where they
/// diverge, the file keeps winning whole: a divergence is the file's own
/// generation (a rotation rewrote it) and memory cannot claim it. Comparing the
/// two is a length test plus a `starts_with` over `M: PartialEq`, which is the
/// same equality [`Session::set_subagent_messages`] already leans on.
///
/// A file whose `subagents` row vanished gets
/// the row back, since the transcript is the content and a row is only the index
/// into it; no row is ever dropped here. Reading writes nothing. A row with no
/// file stays a row with no transcript, which is how a task whose file a seal
/// parked in the archive reads back: an empty tab and not a missing one.
///
/// A sealed row is not read at all, and neither is the log's inline copy of it:
/// the archive is the only place those bytes belong, and a file a broken build
/// left behind for one is a stray the next save prunes. Reading it back would
/// make the load pay for a payload nothing may point at again.
fn apply_sub_files<M: DeserializeOwned + ToolUseSource + PartialEq, U, T: DeserializeOwned>(
    session: &mut Session<M, U, T>,
    sub_dir: &Path,
) {
    let sealed = sealed_ids(session);
    for id in &sealed {
        session.subagent_messages.remove(id);
    }
    let mut files = sub_files(sub_dir);
    files.sort();

    for (id, path) in files {
        if sealed.contains(&id) {
            continue;
        }
        let has_row = session.subagents.iter().any(|sa| sa.tool_use_id == id);
        if !has_row {
            session.subagents.push(StoredSubagent {
                name: FALLBACK_SUBAGENT_NAME.into(),
                tool_use_id: id.clone(),
                model: None,
                thinking: None,
                fast: false,
                plugin: None,
                cost: None,
                started_at: None,
                ended_at: None,
                sealed: false,
            });
        }
        let (msgs, outs) = load_sub_file(&path);
        let inline_longer = session
            .subagent_messages
            .get(&id)
            .filter(|inline| inline.len() > msgs.len() && inline.starts_with(&msgs))
            .cloned();
        let transcript = match inline_longer {
            Some(inline) => inline,
            None => Arc::new(msgs),
        };
        session.subagent_messages.insert(id.clone(), transcript);
        for (out_id, output) in outs {
            session.tool_owners.insert(out_id.clone(), id.clone());
            session.tool_outputs.insert(out_id, output);
        }
    }
}

/// One subagent transcript file: its messages, and the outputs of the calls
/// those messages name. A line that no longer parses is skipped, so a kill
/// mid-append costs its last partial record and not the run.
fn load_sub_file<M: DeserializeOwned + ToolUseSource, T: DeserializeOwned>(
    path: &Path,
) -> (Vec<M>, HashMap<String, Arc<T>>) {
    let Ok(data) = fs::read(path) else {
        return (Vec::new(), HashMap::new());
    };
    let mut messages = Vec::new();
    let mut outputs = HashMap::new();
    for line in data.split(|&b| b == b'\n') {
        if line.is_empty() {
            continue;
        }
        match serde_json::from_slice::<SubRecord<M, T>>(line) {
            Ok(SubRecord::Msg { d }) => messages.push(d),
            Ok(SubRecord::Out { id, d }) => {
                outputs.insert(id, Arc::new(d));
            }
            Ok(SubRecord::Other) => {}
            Err(e) => warn!(
                path = %path.display(),
                error = %e,
                "skipping unreadable subagent transcript record",
            ),
        }
    }
    let live: HashSet<String> = messages.iter().flat_map(|m| m.tool_use_ids()).collect();
    outputs.retain(|id, _| live.contains(id));
    (messages, outputs)
}

/// The sidecar wins where it is at least as fresh as the log's trailing meta
/// record: a session converted by this build keeps its stale inline metas until
/// its next canonical rewrite, and they are the ones an append-free load would
/// otherwise read. Recency and not mere presence is the rule, because the build
/// this one competes with never writes a sidecar at all: after a run of it, the
/// inline meta is the newest word on the session, and an unconditional sidecar
/// would silently revert the title, the costs, the draft and the message queue
/// (which re-runs prompts that already ran) and then persist that regression on
/// the next save. No sidecar, no change, which is the legacy behavior. Reading
/// one writes nothing.
fn apply_meta_file<M, U: DeserializeOwned, T>(session: &mut Session<M, U, T>, log: &Path) {
    let path = meta_file_of(log);
    let Ok(data) = fs::read(&path) else { return };
    match serde_json::from_slice::<MetaSnapshot<U>>(&data) {
        Ok(snapshot) if snapshot.updated_at >= session.updated_at => {
            session.title = snapshot.title;
            session.token_usage = snapshot.token_usage;
            session.updated_at = snapshot.updated_at;
            session.subagents = snapshot.subagents;
            let mut usage_by_spec = snapshot.usage_by_spec;
            rekey_bare_usage(&session.model, &mut usage_by_spec, snapshot.usage_by_model);
            session.usage_by_spec = usage_by_spec;
            session.meta = snapshot.meta;
        }
        Ok(stale) => info!(
            path = %path.display(),
            log_updated_at = session.updated_at,
            sidecar_updated_at = stale.updated_at,
            "session meta file is older than the log's own meta; keeping the log's",
        ),
        Err(e) => warn!(
            path = %path.display(),
            error = %e,
            "unreadable session meta file; falling back to the log's own meta",
        ),
    }
}

/// The grants, from `<id>.perm.json` and from nowhere else, once that file
/// exists. No recency contest here: the meta sidecar and the log's inline meta
/// records stopped being able to say what a session may do the day the perm
/// file first appeared beside them, so bytes they still carry are inert, newer
/// or not. That is the security property the split buys, and it is what a
/// sandbox has to protect to hold.
///
/// A perm file that does not parse reads as *no* grants, not as no perm file:
/// absence means never-migrated, which is why absence may fall back to the
/// older formats, while a damaged owner must not revive the grants it
/// replaced. Default-deny on damage is the same direction an unreadable policy
/// file takes everywhere else, and costs the user a re-ask, never a widening.
///
/// No perm file leaves the meta as the load left it, which is the pre-split
/// answer: whatever the newer of the two older formats held. A session that
/// never saw this split keeps resuming with its grants, and its first save
/// writes this file and moves them out of the meta for good. An archived window
/// has no such file beside it either, so a cold window reads the grants its own
/// log carries, which nothing resumes from.
fn apply_perm_file<M, U, T>(session: &mut Session<M, U, T>, log: &Path) {
    let path = perm_file_of(log);
    let Ok(data) = fs::read(&path) else { return };
    let perms = match serde_json::from_slice::<SessionPerms>(&data) {
        Ok(perms) => perms,
        Err(e) => {
            warn!(
                path = %path.display(),
                error = %e,
                "unreadable session permission file; treating the session as granted nothing",
            );
            SessionPerms::default()
        }
    };
    session.meta.session_rules = perms.session_rules;
    session.meta.yolo = perms.yolo;
}

// -- Session impl --

impl<M, U, T> Session<M, U, T>
where
    M: Serialize + DeserializeOwned + TitleSource + ToolUseSource + Clone,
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
            tool_owners: HashMap::new(),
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
            sub_rotations: HashMap::new(),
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
    /// and subagent histories included, except a sealed task's: the archive
    /// holds those bytes, and the copy inherits the row, so a fork of a session
    /// that sealed gigabytes does not pay for them again. Spending does not: the
    /// fork is billed for the turns it runs, and counting the original's again
    /// would bill them twice. The epoch is minted fresh because no append cursor
    /// into the file this was read from says anything about the new one.
    ///
    /// The fork runs beside the original, so nothing the original still owns
    /// can be shared. Queued prompts stay behind, or both would run them. The
    /// plan is copied into a file of its own, or planning in one would write
    /// over the other's. The grants ride along in memory and become the fork's
    /// own `<id>.perm.json` at its first save: a copy of the conversation is
    /// the same conversation, and the user said allow to it once.
    pub fn fork(mut self, id: MakiId, cwd: &str, storage: &StateDir) -> Result<Self, StorageError> {
        self.meta.queued_messages.clear();
        for sealed in sealed_ids(&self) {
            self.subagent_messages.remove(&sealed);
        }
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
            self.sealed_by = SealedBy::Compaction;
        }
        self.messages = Arc::new(messages);
        self.rewrite_messages();
    }

    pub fn truncate_messages(&mut self, len: usize) {
        if len >= self.messages.len() {
            return;
        }
        Arc::make_mut(&mut self.messages).truncate(len);
        self.sealed_by = SealedBy::Rewind;
        self.rewrite_messages();
    }

    /// Cuts the transcript to its first `keep` messages and drops everything
    /// that cut orphaned: the outputs of the calls the dropped turns named, and
    /// the transcripts, rows and outputs of the tasks those turns held. The
    /// session is told the same thing whichever way its log follows, so a rewind
    /// through [`SessionLog::rewind_to`] and one a caller makes by hand agree.
    ///
    /// The outputs go with their calls because nothing can point at them any
    /// more: a rewind that left them in the map would have the next append find
    /// them unsaved and write them back into the file the cut just shrank.
    pub fn cut_to(&mut self, keep: usize, tool_ids: impl Fn(&M) -> Vec<String>) {
        let dropped = self.dropped_tool_ids(&self.messages[..keep], &tool_ids);
        self.truncate_messages(keep);
        self.drop_tool_state_of(&dropped, &tool_ids);
        self.prune_orphans(tool_ids);
    }

    /// Adopting a producer's snapshot inherits its run token, so the log's
    /// cursors survive exactly when the snapshot was an append.
    fn set_history(&mut self, snapshot: &HistorySnapshot<M>)
    where
        M: PartialEq,
    {
        // Only compaction drops turns from a producer's history. A snapshot
        // from the same run is an append, so it skips the compare.
        if snapshot.epoch != self.epoch && drops_messages(&self.messages, &snapshot.messages) {
            self.sealed_by = SealedBy::Compaction;
        }
        self.messages = Arc::clone(&snapshot.messages);
        self.frame = snapshot.frame.clone();
        self.epoch = snapshot.epoch;
        self.touch();
    }

    /// Applies everything the owner mirrors from live state. It takes an `Arc`
    /// and checks for a real change first because `Arc::make_mut` deep-copies
    /// the whole session while the writer still holds the last snapshot, and an
    /// idle session should not pay for that every frame.
    pub fn checkpoint(
        this: &mut Arc<Self>,
        history: Option<&HistorySnapshot<M>>,
        meta: SessionMeta,
        token_usage: U,
        tool_ids: impl Fn(&M) -> Vec<String>,
    ) where
        M: Clone + PartialEq,
        U: PartialEq + Clone,
        T: Clone,
    {
        let history = history.filter(|h| {
            !Arc::ptr_eq(&this.messages, &h.messages)
                || this.frame.as_ref().map(Arc::as_ptr) != h.frame.as_ref().map(Arc::as_ptr)
        });
        if history.is_none() && this.meta == meta && this.token_usage == token_usage {
            return;
        }
        let dropped = history
            .map(|h| this.dropped_tool_ids(&h.messages, &tool_ids))
            .unwrap_or_default();
        let session = Arc::make_mut(this);
        // The meta goes first: it is what says which runs are still going beside
        // the chat, and the drop below reads it to decide which transcripts may
        // not leave with the turns that named them.
        session.set_meta(meta);
        if let Some(snapshot) = history {
            session.set_history(snapshot);
            // Compaction drops turns from the snapshot, so the transcripts of
            // the calls they held go with them and every later rewrite and
            // archive stays at the session stretch it belongs to. Only those
            // ids are pruned: a run beside the chat is not in the transcript
            // yet and must survive the appends its parent keeps making.
            session.drop_tool_state_of(&dropped, &tool_ids);
            // The title comes from the messages, so it goes stale exactly when
            // they move.
            session.update_title_if_default(snapshot.title_source.as_deref());
        }
        session.set_token_usage(token_usage);
    }

    /// A change under an existing id is not expressible as an append, so it
    /// voids the cursors; a new id is a pure append.
    ///
    /// `owner` names the subagent whose transcript references this call, or
    /// `None` for the main one, and the caller has to say it because it cannot
    /// be looked up: the output lands while the call is still running, before
    /// the message carrying its `tool_use` id reaches any transcript. The
    /// caller reading the event that carries the output is the only thing that
    /// knows who made the call.
    pub fn insert_tool_output(&mut self, id: String, owner: Option<&str>, output: Arc<T>) {
        match owner {
            Some(sub) => {
                self.tool_owners.insert(id.clone(), sub.to_owned());
            }
            None => {
                self.tool_owners.remove(&id);
            }
        }
        if self.tool_outputs.insert(id, output).is_some() {
            self.rewrite();
        } else {
            self.touch();
        }
    }

    /// A transcript that only grew is appended like the main log. A plugin
    /// task hands its whole history over after every prompt, so without this
    /// each prompt would rewrite the session file. Anything else (its own
    /// compaction, a rewritten turn) cannot be an append: it owes that file a
    /// rotation, which parks the copy on disk under `archive/<id>/subagents/` and
    /// writes this one whole in its place. Neither turns the main log over, and
    /// no cursor into it is voided by it. The outputs of the calls the new copy
    /// no longer names leave with the file that held them, so the map can keep
    /// them for as long as the UI still shows the task.
    pub fn set_subagent_messages(&mut self, id: String, msgs: Vec<M>)
    where
        M: PartialEq,
    {
        let grew = match self.subagent_messages.get(&id) {
            Some(old) if msgs.starts_with(old) => {
                if msgs.len() == old.len() {
                    return;
                }
                true
            }
            Some(_) => false,
            None => true,
        };
        if !grew {
            *self.sub_rotations.entry(id.clone()).or_default() += 1;
        }
        self.subagent_messages.insert(id, Arc::new(msgs));
        self.touch();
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

    fn set_meta(&mut self, meta: SessionMeta) {
        if self.meta == meta {
            return;
        }
        self.meta = meta;
        self.touch_soft();
    }

    pub fn subagents(&self) -> &[StoredSubagent] {
        &self.subagents
    }

    /// A seal is storage's to know, not the caller's to restate: a row that was
    /// sealed stays sealed whoever hands the list back, or a task list mirrored
    /// from a UI would clear the marker and the archive's payload would come
    /// back as a live file.
    pub fn set_subagents(&mut self, mut subagents: Vec<StoredSubagent>) {
        for row in &mut subagents {
            row.sealed |= self
                .subagents
                .iter()
                .any(|sa| sa.sealed && sa.tool_use_id == row.tool_use_id);
        }
        if self.subagents == subagents {
            return;
        }
        self.subagents = subagents;
        self.touch();
    }

    /// An append cannot take a transcript back out of the log, so this is a
    /// rewrite, and the rewrite drops the transcript's file: the outputs of its
    /// own calls ride that file, so they leave with it and the map can keep
    /// them for as long as the UI still shows the task.
    pub fn remove_subagent(&mut self, id: &str) {
        let removed = self.subagent_messages.remove(id);
        let len = self.subagents.len();
        self.subagents.retain(|sa| sa.tool_use_id != id);
        if removed.is_some() || self.subagents.len() != len {
            self.rewrite();
        }
    }

    /// The tool ids the turns behind `new` lose against this log. A pure
    /// append loses none, so only a compaction or a rewritten log ever
    /// yields a non-empty set.
    fn dropped_tool_ids(&self, new: &[M], tool_ids: impl Fn(&M) -> Vec<String>) -> HashSet<String> {
        let kept: HashSet<String> = new.iter().flat_map(&tool_ids).collect();
        self.messages
            .iter()
            .flat_map(&tool_ids)
            .filter(|id| !kept.contains(id))
            .collect()
    }

    /// Drops the state the given calls held the way [`Self::remove_subagent`]
    /// does for one: their transcripts, their rows, and the outputs that were
    /// the render copy of those calls, of a call their transcript named, or of
    /// a call that filed itself under one of them. Only ids that left the log
    /// are in scope, so runs living beside the chat (a task moved to the
    /// background, a plugin run whose transcript arrives when its prompt ends)
    /// keep their state while they are live. A backgrounded run is live for as
    /// long as the receipt is owed, which is what
    /// [`live_sub_ids`] counts it by and what the seal of the same save agrees
    /// with: a transcript this drops and that seal skips would leave its file
    /// behind with no row and no payload to say so, and the next prune would
    /// delete the only copy of it.
    ///
    /// The outputs go because nothing can point at them any more: an output
    /// record is the render copy of a call some message names, so one the map
    /// still holds is left out of the next canonical write and the append after
    /// it finds it unsaved and pays for it into the main log again. That is the
    /// bloat a compaction or a rewind was meant to buy once, written every save
    /// after, and a scan of every output the session ever held in between.
    ///
    /// Does not touch the cursors; the caller's log replacement already voided
    /// them when it matters.
    fn drop_tool_state_of(
        &mut self,
        dropped: &HashSet<String>,
        tool_ids: impl Fn(&M) -> Vec<String>,
    ) {
        let pending = &self.meta.pending_background;
        let gone: HashSet<String> = dropped
            .iter()
            .filter(|id| !pending.contains(*id))
            .cloned()
            .collect();
        if gone.is_empty() {
            return;
        }
        let mut stale: HashSet<String> = gone.clone();
        for id in &gone {
            if let Some(msgs) = self.subagent_messages.remove(id) {
                stale.extend(msgs.iter().flat_map(&tool_ids));
            }
        }
        self.subagents.retain(|sa| !gone.contains(&sa.tool_use_id));
        stale.extend(
            self.tool_owners
                .iter()
                .filter(|(_, owner)| gone.contains(owner.as_str()))
                .map(|(out_id, _)| out_id.clone()),
        );
        // What still has a file to be written into: the calls the log names, the
        // runs still owed a receipt, a plugin's own run, and everything a
        // surviving transcript names or nests. A call a surviving task filed
        // counts too: its output lands before the line that names it does.
        let mut live = live_tool_ids(self, &tool_ids);
        live.extend(
            self.tool_owners
                .iter()
                .filter(|(_, owner)| !gone.contains(owner.as_str()))
                .map(|(out_id, _)| out_id.clone()),
        );
        self.tool_outputs
            .retain(|id, _| live.contains(id) || !stale.contains(id));
        self.tool_owners
            .retain(|id, _| self.tool_outputs.contains_key(id));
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

    /// A per-session override of the model's own context window; `None`
    /// restores it. It rides the `meta` record, which appends carry, so the
    /// log is not rewritten for it.
    pub fn set_context_window(&mut self, window: Option<u32>) {
        if self.meta.context_window == window {
            return;
        }
        self.meta.context_window = window;
        self.touch();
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

    /// After `messages` loses turns (rewind), state keyed by tool_use_id can
    /// point at calls that no longer exist. On restore that shows up as ghost
    /// subagent tabs, and every later rewrite and archive would carry them
    /// again, so this drops every transcript and row not reachable from
    /// `messages`. A plugin task is never reachable from them: its plugin runs
    /// it beside the chat, so a rewind leaves it alone, and so does a run the
    /// model is still waiting a receipt for.
    ///
    /// The outputs of what goes leave with it, through the same drop a
    /// compaction routes its ids through: a rewind that left them in the map
    /// would have its next append write them back into the main log, which the
    /// canonical cut just took out of it. A call of a task that survives the cut
    /// keeps its output, transcript named or not.
    ///
    /// The set a transcript is kept by is one hop from `messages`, not the walk
    /// [`live_sub_ids`] takes: a nested task of a surviving one has never been
    /// reachable from a cut transcript, and a rewind has always taken it. Only
    /// the output check below walks that far, because a render copy needs a file
    /// to live in and not a name in the chat.
    ///
    /// If you add another field keyed by tool_use_id, prune it here too.
    pub fn prune_orphans(&mut self, tool_ids: impl Fn(&M) -> Vec<String>) {
        let mut kept: HashSet<String> = self.messages.iter().flat_map(&tool_ids).collect();
        kept.extend(
            self.subagents
                .iter()
                .filter(|sa| sa.plugin.is_some())
                .map(|sa| sa.tool_use_id.clone()),
        );
        kept.extend(self.meta.pending_background.iter().cloned());
        let dropped: HashSet<String> = self
            .subagent_messages
            .keys()
            .chain(self.subagents.iter().map(|sa| &sa.tool_use_id))
            .filter(|id| !kept.contains(*id))
            .cloned()
            .collect();
        self.drop_tool_state_of(&dropped, tool_ids);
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

    pub fn load(id: MakiId, dir: &StateDir) -> Result<Self, SessionError>
    where
        M: PartialEq,
    {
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
        // An archive window is self-contained: its subagent transcripts are the
        // inline ones it was sealed with, not the live session's newer files.
        load_session_at(&path).map(Some)
    }

    /// One task's transcript as cold storage holds it for window `seq`, read out of
    /// `archive/<id>/subagents/<stem>/<gen>.jsonl` on request. Nothing else reads
    /// those bytes: a session load never looks in the archive, which is what keeps
    /// cold storage from being a load-time hazard.
    ///
    /// A window answers with the generation it sealed, and with the newest copy the
    /// archive holds when its own seal left no copy of the task. One save stamps the
    /// window and every transcript it parks with the same
    /// [`ArchiveMeta::sealed_at`], so the two sidecars are the join, and a task is
    /// sealed at most once per save, so a window has one match. Seals are timed to
    /// the second, so two saves inside one second share the generations that instant
    /// parked, and a task sealed by both answers with the newer, which is the later
    /// save. The join covers a task the same seal retired; one that outlived its own
    /// window is filed at whichever later seal moved its bytes, so the window it
    /// belongs to matches nothing and the newest copy stands in for one it cannot
    /// name.
    ///
    /// Cold storage answers for what it holds and nothing else: a task the archive
    /// never got, a file that is gone or one whose lines no longer parse all read as
    /// empty, so this never fails a caller.
    pub fn archive_subagent(id: MakiId, seq: u64, tool_use_id: &str, dir: &StateDir) -> Vec<M> {
        Self::archive_subagent_in(id, seq, tool_use_id, &dir.path().join(SESSIONS_DIR))
    }

    pub fn archive_subagent_in(id: MakiId, seq: u64, tool_use_id: &str, dir: &Path) -> Vec<M> {
        let archive_dir = archive_dir_in(dir, id);
        let window = archive_dir.join(format!("{seq}.jsonl"));
        if !window.is_file() {
            return Vec::new();
        }
        let sub_archive = sub_archive_dir(&archive_dir, tool_use_id);
        let sealed_at = read_archive_meta(&window).sealed_at;
        let generation = generations_sealed_at(&sub_archive, sealed_at)
            .last()
            .copied()
            .or_else(|| newest_generation(&sub_archive));
        let Some(generation) = generation else {
            return Vec::new();
        };
        let (messages, _) = load_sub_file::<M, T>(&sub_archive.join(format!("{generation}.jsonl")));
        messages
    }

    /// When the session began, from its header record alone. `None` when the
    /// file is missing or its header no longer parses.
    pub fn started_at(id: MakiId, dir: &StateDir) -> Option<u64> {
        Self::started_at_in(id, &dir.path().join(SESSIONS_DIR))
    }

    pub fn started_at_in(id: MakiId, dir: &Path) -> Option<u64> {
        let path = locate_session_file(dir, id)?;
        let mut file = File::open(path).ok()?;
        let mut line = String::new();
        BufReader::new(&mut file).read_line(&mut line).ok()?;
        let header: JsonlHeader = serde_json::from_str(line.trim_end()).ok()?;
        Some(header.created_at)
    }

    pub fn load_from(id: MakiId, dir: &Path) -> Result<Self, SessionError>
    where
        M: PartialEq,
    {
        Self::read_from(id, dir, None)
    }

    /// Reads a session this process means to write, lock first. Reading first
    /// leaves a window for someone to replace the transcript before the claim.
    /// It also means a conflict shows up before the user has typed anything.
    pub fn claim_and_load(id: MakiId, dir: &StateDir) -> Result<(Self, SessionClaim), SessionError>
    where
        M: PartialEq,
    {
        Self::claim_and_load_from(id, &dir.ensure_subdir(SESSIONS_DIR)?)
    }

    pub fn claim_and_load_from(id: MakiId, dir: &Path) -> Result<(Self, SessionClaim), SessionError>
    where
        M: PartialEq,
    {
        let claim = SessionClaim::acquire_in(id, dir)?;
        let session = Self::read_from(id, dir, Some(&claim))?;
        Ok((session, claim))
    }

    /// Rereads a session under a claim this process already holds. Claiming
    /// again would conflict with ourselves, and letting go first would let
    /// another process in.
    pub fn load_claimed(claim: &SessionClaim, dir: &StateDir) -> Result<Self, SessionError>
    where
        M: PartialEq,
    {
        Self::read_from(claim.id(), &dir.ensure_subdir(SESSIONS_DIR)?, Some(claim))
    }

    /// A held claim is passed down so a legacy migration, which is a write,
    /// does not try to take a lock this process already has.
    fn read_from(id: MakiId, dir: &Path, claim: Option<&SessionClaim>) -> Result<Self, SessionError>
    where
        M: PartialEq,
    {
        let Some(path) = locate_session_file(dir, id) else {
            return Err(StorageError::NotFound(id.to_string()).into());
        };
        let mut session = load_live_session::<M, U, T>(dir, &path)?;
        if path != jsonl_path(dir, id) {
            migrate_legacy(dir, &mut session, claim);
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
    ) -> Result<Option<(Self, SessionClaim)>, SessionError>
    where
        M: PartialEq,
    {
        Self::claim_latest_in(cwd, &dir.ensure_subdir(SESSIONS_DIR)?)
    }

    pub fn claim_latest_in(
        cwd: &str,
        dir: &Path,
    ) -> Result<Option<(Self, SessionClaim)>, SessionError>
    where
        M: PartialEq,
    {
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
    pub fn read_only(id: MakiId, dir: &StateDir) -> Result<Self, SessionError>
    where
        M: PartialEq,
    {
        Self::read_only_from(id, &dir.path().join(SESSIONS_DIR))
    }

    pub fn read_only_from(id: MakiId, dir: &Path) -> Result<Self, SessionError>
    where
        M: PartialEq,
    {
        let path =
            locate_session_file(dir, id).ok_or_else(|| StorageError::NotFound(id.to_string()))?;
        load_live_session(dir, &path)
    }

    /// `typed` stands in for the first message's text, which may hold a
    /// layer's rewrite of what the user typed.
    pub fn update_title_if_default(&mut self, typed: Option<&str>) {
        if self.title == DEFAULT_TITLE {
            let title = title_from(
                typed.or_else(|| self.messages.iter().find_map(|m| m.first_user_text())),
            );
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
        let log = jsonl_path(dir, id);
        let mut removed = try_remove(&log)?;
        // Its removal counts for nothing: a sidecar nobody could delete must
        // not make a session look like it was still here.
        try_remove(&meta_file_of(&log))?;
        try_remove(&perm_file_of(&log))?;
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
        if !removed {
            return Err(StorageError::NotFound(id.to_string()).into());
        }
        remove_from_cwd_index(dir, id)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Effort;
    use super::StoredFrame;
    use super::StoredThinking;
    use super::ThinkingParseError;
    #[cfg(unix)]
    use super::canonical_key;
    use super::{
        ARCHIVE_DIR, CURSOR_AHEAD, CWD_INDEX_FILE, DATA_DIR, DEFAULT_TITLE, FALLBACK_SUBAGENT_NAME,
        FRAME_PREFIX, FRAME_TOMBSTONE, LOG_BEHIND, LOG_BLOATED, MAX_APPENDS, MAX_SUB_STEM,
        MAX_TITLE_LEN, MSG_PREFIX, SESSION_VERSION, SESSIONS_DIR, SUBAGENTS_DIR,
        SUBFILES_CHANGED_UNDERNEATH, SealedBy, SessionPerms, StoredEffect, StoredRule,
        StoredSubagent, SubRecord, TAIL_BUF, generate_title, is_jsonl, jsonl_path, load_cwd_index,
        lock_path, locks_dir, meta_file_of, next_epoch, perm_file_of, read_archive_meta,
        sub_archive_dir, sub_dir_in, sub_file_in, sub_file_name, sub_id_of_stem, update_cwd_index,
        write_full_session,
    };
    use super::{
        ArchiveWindow, HistorySnapshot, LOG_FORMAT_VERSION, NEWER_LOG_FORMAT,
        OLDEST_LOG_FORMAT_VERSION, SCAN_CACHE_FILE, Session, SessionClaim, SessionError,
        SessionLog, SessionMeta, StorageError, StoredWriters, TitleSource, ToolUseSource,
        check_log_format, frame_record,
    };
    use crate::StateDir;
    use crate::frame::PromptFacts;
    use crate::id::MakiId;
    use crate::paths::session_task_logs_dir;
    use serde_json::{Value, json};
    use std::collections::{BTreeMap, HashMap};
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::SystemTime;
    use tempfile::TempDir;
    use test_case::test_case;

    type TestSession = Session<Value, Value, Value>;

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
    const PENDING_DRAFT: &str = "half typed thought";
    const QUEUED_PROMPT: &str = "and then the tests";
    const FORK_PLAN: &str = "1. split the parser";
    /// Two of these already break the byte budget.
    const EXISTING_ARCHIVE_SEQ: u64 = 7;
    /// Seal times a test pins, so a window to generation join is decided by the
    /// sidecars and not by how fast two saves ran.
    const FIRST_SEAL: u64 = 1_700_000_000;
    const SECOND_SEAL: u64 = FIRST_SEAL + 60;
    const THIRD_SEAL: u64 = SECOND_SEAL + 60;
    const ALL_RECORDED: usize = usize::MAX;
    const FRAME_TAG: &str = r#""t":"frame""#;
    const FRAME_SYSTEM: &str = "system";
    const NEXT_FRAME_SYSTEM: &str = "system after compaction";
    const LATE_MCP_TOOLS: [&str; 3] = ["github__search", "linear__issue", "sentry__events"];
    const TYPED_PROMPT: &str = "fix the login bug";
    const REWRITTEN_PROMPT: &str = "memories: the login uses OAuth. fix the login bug";
    /// An inline `meta` record starts with this.
    const META_TAG: &str = r#"{"t":"meta""#;
    /// An inline `sub_msg` record starts with this.
    const SUB_TAG: &str = r#"{"t":"sub_msg""#;
    /// What a transcript file line starts with.
    const MSG_TAG: &str = r#"{"t":"msg""#;
    const ONLY_SUB_1_REWRITTEN: &str = "a replacement touches its own file and no other";
    const TRANSCRIPT_THROUGH_FILE: &str = "the sub's own file takes the tail, not the log";
    const HALF_LINE: &str = "{\"t\":\"msg\",\"d\":{\"ro";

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

    /// A test message names its call either in a `tool` field or, where a test
    /// uses bare strings as messages, by being the id itself.
    impl ToolUseSource for Value {
        fn tool_use_ids(&self) -> Vec<String> {
            if let Some(id) = self.get("tool").and_then(Value::as_str) {
                return vec![id.to_owned()];
            }
            self.as_str().map(str::to_owned).into_iter().collect()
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
    /// `checkpoint`. The transcripts of the calls its dropped turns held go with
    /// them, and so do their outputs: an output record is the render copy of a
    /// call some message of the same file names, so holding one whose call left
    /// would only let a later append write it back into the log that just
    /// dropped it.
    #[test]
    fn checkpoint_adoption_leaves_dropped_state_out_of_the_rewrite() {
        fn ids(m: &Value) -> Vec<String> {
            m.as_str().into_iter().map(str::to_owned).collect()
        }
        let mut plain: TestSession = Session::new("model", "/p");
        plain.push_message("gone".into());
        plain.push_message("kept".into());
        plain
            .subagent_messages
            .insert("gone".into(), Arc::new(vec![Value::from("sub-tool")]));
        plain.insert_tool_output("gone".into(), None, Arc::new(Value::Null));
        plain.insert_tool_output("kept".into(), None, Arc::new(Value::Null));
        plain.insert_tool_output("sub-tool".into(), Some("gone"), Arc::new(Value::Null));
        let mut session = Arc::new(plain);
        let snapshot = HistorySnapshot::new(vec![Value::from("kept")]);
        let meta = session.meta.clone();

        Session::checkpoint(&mut session, Some(&snapshot), meta, Value::Null, ids);

        assert!(session.subagent_messages.is_empty(), "the task went");
        assert!(
            !session.tool_outputs().contains_key("gone"),
            "the dropped call's render copy leaves the map with its transcript"
        );
        assert!(
            !session.tool_outputs().contains_key("sub-tool"),
            "and so does the one its transcript named"
        );
        assert!(session.tool_outputs().contains_key("kept"));

        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        drop(
            SessionLog::rewrite(dir, &claim_id(dir, session.id), Arc::make_mut(&mut session))
                .unwrap(),
        );
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        let mut ids: Vec<&String> = loaded.tool_outputs().keys().collect();
        ids.sort();
        assert_eq!(ids, ["kept"], "what no message names leaves the log");
    }

    /// A task moved to the background saves its transcript only when the
    /// prompt ends, so its ids stay unreachable from the log while it runs.
    /// Pruning the ids an append lost (none) instead of everything
    /// unreachable keeps it alive across its parent's turns.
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
        plain.insert_tool_output("live-task".into(), None, Arc::new(Value::Null));
        plain.insert_tool_output("live-tool".into(), None, Arc::new(Value::Null));
        let mut session = Arc::new(plain);
        let snapshot = HistorySnapshot::new(vec![Value::from("turn-one"), Value::from("turn-two")]);
        let meta = session.meta.clone();

        Session::checkpoint(&mut session, Some(&snapshot), meta, Value::Null, ids);

        assert!(session.subagent_messages.contains_key("live-task"));
        assert!(session.tool_outputs().contains_key("live-task"));
        assert!(session.tool_outputs().contains_key("live-tool"));
    }

    /// The repair a rewind or a restore needs: a transcript whose task left the
    /// log would come back as a ghost tab and ride every later rewrite. Its own
    /// outputs and the ones its transcript named leave with it, since nothing
    /// can point at them any more and an append would otherwise put them back
    /// into the log. The calls of a task that survives the cut keep theirs, and
    /// so does an output no message has named yet: that is a call still running,
    /// and the append's own check is what keeps it out of the file until it is
    /// named.
    #[test]
    fn prune_orphans_drops_the_outputs_of_the_transcripts_it_drops() {
        fn ids(m: &Value) -> Vec<String> {
            vec![m.as_str().unwrap().to_owned()]
        }
        fn subagent(id: &str, plugin: Option<&str>) -> StoredSubagent {
            StoredSubagent {
                tool_use_id: id.into(),
                name: "sub".into(),
                model: None,
                thinking: None,
                fast: false,
                plugin: plugin.map(Arc::from),
                cost: None,
                started_at: None,
                ended_at: None,
                sealed: false,
            }
        }

        let mut session: TestSession = Session::new("model", "/p");
        session.push_message("task-live".into());
        for (task, tool) in [
            ("task-live", "sub-tool"),
            ("task-stale", "stale-sub-tool"),
            ("session-monitor", "monitor-tool"),
        ] {
            session
                .subagent_messages
                .insert(task.into(), Arc::new(vec![tool.into()]));
        }
        session.set_subagents(vec![
            subagent("task-live", None),
            subagent("task-stale", None),
            subagent("session-monitor", Some("ci")),
        ]);
        for id in [
            "task-live",
            "sub-tool",
            "stale-sub-tool",
            "monitor-tool",
            "orphan",
        ] {
            session.insert_tool_output(id.into(), None, Arc::new(Value::Null));
        }

        session.prune_orphans(ids);

        let mut transcripts: Vec<_> = session.subagent_messages().keys().collect();
        transcripts.sort();
        assert_eq!(transcripts, ["session-monitor", "task-live"]);
        let subagent_ids: Vec<_> = session
            .subagents()
            .iter()
            .map(|sa| sa.tool_use_id.as_str())
            .collect();
        assert_eq!(subagent_ids, ["task-live", "session-monitor"]);
        let mut outputs: Vec<_> = session.tool_outputs().keys().cloned().collect();
        outputs.sort();
        assert_eq!(
            outputs,
            ["monitor-tool", "orphan", "sub-tool", "task-live"],
            "only the orphaned task's own call followed its transcript out"
        );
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
        session.insert_tool_output(TOOL_ID.into(), None, Arc::new(Value::from("out")));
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

    /// A fork runs beside the original, so it leaves the queue to the original
    /// and plans in a file of its own, starting from the plan so far if there
    /// is one.
    #[test_case(Some(FORK_PLAN) ; "written_plan_is_copied")]
    #[test_case(None ; "unwritten_plan_gets_a_fresh_path")]
    fn fork_shares_neither_the_queue_nor_the_plan_file(plan: Option<&str>) {
        let tmp = TempDir::new().unwrap();
        let original_plan = tmp.path().join("original.md");
        if let Some(plan) = plan {
            fs::write(&original_plan, plan).unwrap();
        }
        let mut session: TestSession = Session::new("m", "/project");
        session.meta.queued_messages = vec![QUEUED_PROMPT.into()];
        session.meta.plan_path = Some(original_plan.to_string_lossy().into_owned());

        let forked = session
            .fork(
                MakiId::generate(),
                "/project",
                &StateDir::from_path(tmp.path().to_path_buf()),
            )
            .unwrap();

        assert!(forked.meta.queued_messages.is_empty());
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

        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();

        session.push_message(tool_message("tool-1"));
        session.push_message(user_message("second"));
        session.insert_tool_output(
            "tool-1".into(),
            None,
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
        );
        Arc::make_mut(&mut session)
            .set_subagent_messages("sub-1".into(), vec![user_message("old")]);
        let mut log =
            SessionLog::rewrite(dir, &claim_for(dir, &session), Arc::make_mut(&mut session))
                .unwrap();

        Arc::make_mut(&mut session)
            .set_subagent_messages("sub-1".into(), vec![user_message("new")]);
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
        );
        write_through(&mut log, dir, Arc::make_mut(&mut session));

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
        );
        let mut log =
            SessionLog::rewrite(dir, &claim_for(dir, &session), Arc::make_mut(&mut session))
                .unwrap();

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
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();

        session.set_frame(None);
        let next = next_system.map(|system| Arc::new(frame_with_system(system)));
        session.set_frame(next.clone());
        write_through(&mut log, dir, &mut session);
        session.push_message(assistant_message("reply"));
        write_through(&mut log, dir, &mut session);

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.frame(), next.as_ref());
        assert_same_session(&loaded, &session);
    }

    #[test]
    fn replacing_subagent_messages_rewrites_the_log() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();

        session.set_subagent_messages("sub-1".into(), vec![user_message("old")]);
        write_through(&mut log, dir, &mut session);

        session.set_subagent_messages("sub-1".into(), vec![user_message("new")]);
        write_through(&mut log, dir, &mut session);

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
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();
        session.set_subagent_messages("sub-1".into(), vec![user_message("first")]);
        write_through(&mut log, dir, &mut session);
        let (rewrites, revision) = (session.rewrites, session.revision);

        session.set_subagent_messages("sub-1".into(), vec![user_message("first")]);
        assert_eq!(session.revision, revision);

        session.set_subagent_messages(
            "sub-1".into(),
            vec![user_message("first"), assistant_message("reply")],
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
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();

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
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();

        session.set_model("m2".into());
        session.set_cwd("/new".into());
        assert!(matches!(
            log.append(&claim_for(dir, &session), &session),
            Err(SessionError::LogDiverged { .. })
        ));
        drop(SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap());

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

        session.set_context_window(Some(50_000));
        log.append(&claim_for(dir, &session), &session)
            .expect("a meta change appends");
        assert_eq!(
            TestSession::load_from(session.id, dir)
                .unwrap()
                .meta
                .context_window,
            Some(50_000)
        );

        session.set_context_window(None);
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
        let mut session_a: TestSession = Session::new("m", "/project");
        let session_b: TestSession = Session::new("m", "/project");
        let mut log =
            SessionLog::rewrite(dir, &claim_for(dir, &session_a), &mut session_a).unwrap();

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
        );
        drop(SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap());

        session.truncate_messages(5);
        session.tool_outputs.clear();
        session.subagent_messages.remove("sub-1");
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();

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
            Session::checkpoint(session, Some(&snapshot), meta, Value::Null, no_tool_ids);
            claim.persist(Arc::make_mut(session)).unwrap();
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

    /// A session whose first window ran one finished task, then compacted the
    /// turns holding it away at [`FIRST_SEAL`], which is what parks the
    /// transcript in cold storage beside the window.
    fn archived_task(dir: &Path) -> MakiId {
        let mut session: TestSession = Session::new("m", "/p");
        session.push_message(user_message("one"));
        session.push_message(tool_message("task-1"));
        session.set_subagent_messages("task-1".into(), vec![user_message("sub")]);
        session.set_subagents(vec![subagent_row("task-1", "worker")]);
        let claim = claim_for(dir, &session);
        claim.persist(&mut session).unwrap();
        session.replace_messages(vec![user_message("summary")]);
        session.updated_at = FIRST_SEAL;
        claim.persist(&mut session).unwrap();
        session.id
    }

    /// A window's payload is not in its own log, so reading it back means reading
    /// the generation its seal parked, and only that one.
    #[test]
    fn an_archived_window_reads_back_the_transcript_it_sealed() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let id = archived_task(dir);

        assert_eq!(
            TestSession::archive_subagent_in(id, 1, "task-1", dir),
            vec![user_message("sub")],
            "the window answers with what its own seal parked"
        );
        assert!(
            TestSession::archive_subagent_in(id, 1, "task-none", dir).is_empty(),
            "a task the window sealed nothing for reads as empty"
        );
        assert!(
            TestSession::archive_subagent_in(id, 9, "task-1", dir).is_empty(),
            "so does a window that was never sealed"
        );
    }

    /// Two windows, each sealing a different task. Each reads the generation its own
    /// seal parked by its own sidecar time, and a task it did not seal reads back the
    /// newest copy the archive holds of it, whichever seal parked that one. The seal
    /// times are pinned, so this says what the join is and not how fast two saves
    /// happened to run.
    #[test]
    fn each_window_reads_the_generation_it_sealed() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/p");
        session.push_message(user_message("one"));
        session.push_message(tool_message("task-1"));
        session.push_message(tool_message("task-2"));
        session.set_subagent_messages("task-1".into(), vec![user_message("first work")]);
        session.set_subagent_messages("task-2".into(), vec![user_message("second work")]);
        session.set_subagents(vec![
            subagent_row("task-1", "worker"),
            subagent_row("task-2", "helper"),
        ]);
        let claim = claim_for(dir, &session);
        claim.persist(&mut session).unwrap();

        session.replace_messages(vec![user_message("summary"), tool_message("task-2")]);
        session.updated_at = FIRST_SEAL;
        claim.persist(&mut session).unwrap();
        session.replace_messages(vec![user_message("last summary")]);
        session.updated_at = SECOND_SEAL;
        claim.persist(&mut session).unwrap();

        assert_eq!(
            TestSession::archive_subagent_in(session.id, 1, "task-1", dir),
            vec![user_message("first work")],
            "the window joins its own seal time to the copy it parked"
        );
        assert_eq!(
            TestSession::archive_subagent_in(session.id, 1, "task-2", dir),
            vec![user_message("second work")],
            "task-2 outlived this window, so the newest copy answers for it"
        );
        assert!(
            TestSession::archive_subagent_in(session.id, 1, "task-none", dir).is_empty(),
            "a task the archive never got has no newest copy to fall back to"
        );
        assert_eq!(
            TestSession::archive_subagent_in(session.id, 2, "task-2", dir),
            vec![user_message("second work")],
            "the later window matches its own seal exactly"
        );
        assert_eq!(
            TestSession::archive_subagent_in(session.id, 2, "task-1", dir),
            vec![user_message("first work")],
            "and a task an earlier seal parked answers with that copy as its newest"
        );
    }

    /// The gap a window's own seal time cannot bridge: a task that outlived the
    /// window that spawned it is filed by whichever later seal moved its bytes, so
    /// the spawning window matches nothing and answers with the newest copy the
    /// archive holds. Newest is the highest generation, not the older one the task's
    /// own rotation left behind, and it is the same copy the sealing window reads by
    /// its own time.
    #[test]
    fn a_window_reads_the_newest_copy_of_a_task_a_later_seal_parked() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/p");
        session.push_message(user_message("one"));
        session.push_message(tool_message("task-1"));
        session.set_subagent_messages("task-1".into(), vec![user_message("gen 0")]);
        session.set_subagents(vec![subagent_row("task-1", "worker")]);
        let claim = claim_for(dir, &session);
        claim.persist(&mut session).unwrap();

        // A window whose turns still name the task parks no copy of it, so the
        // archive holds nothing stamped with this window's seal time.
        session.replace_messages(vec![user_message("summary"), tool_message("task-1")]);
        session.updated_at = FIRST_SEAL;
        claim.persist(&mut session).unwrap();

        session.set_subagent_messages("task-1".into(), vec![user_message("gen 1")]);
        session.updated_at = SECOND_SEAL;
        claim.persist(&mut session).unwrap();

        session.replace_messages(vec![user_message("last summary")]);
        session.updated_at = THIRD_SEAL;
        claim.persist(&mut session).unwrap();

        let gens = sub_archive_dir(&archive_dir_for(dir, session.id), "task-1");
        assert_eq!(
            fs::read_to_string(gens.join("1.jsonl")).unwrap(),
            sub_transcript(&[user_message("gen 0")]),
            "the task's own rotation left an older copy"
        );
        assert_eq!(
            fs::read_to_string(gens.join("2.jsonl")).unwrap(),
            sub_transcript(&[user_message("gen 1")]),
            "and the later seal moved the live one after it"
        );
        assert_eq!(
            TestSession::archive_subagent_in(session.id, 1, "task-1", dir),
            vec![user_message("gen 1")],
            "the spawning window answers with the newest copy"
        );
        assert_eq!(
            TestSession::archive_subagent_in(session.id, 2, "task-1", dir),
            vec![user_message("gen 1")],
            "which is the copy the sealing window matches by its own time"
        );
    }

    /// A rewind seals the transcripts its cut orphaned the way a compaction
    /// seals the ones its summary dropped, so its window reads back the same way.
    #[test]
    fn a_rewind_sealed_window_reads_back_its_transcript() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/p");
        session.push_message(user_message("one"));
        session.push_message(tool_message("task-1"));
        session.set_subagent_messages("task-1".into(), vec![user_message("sub")]);
        session.set_subagents(vec![subagent_row("task-1", "worker")]);
        let claim = claim_for(dir, &session);
        claim.persist(&mut session).unwrap();

        claim.rewind(&mut session, 1).unwrap();

        let archive = archive_dir_for(dir, session.id);
        assert_eq!(
            read_archive_meta(&archive.join("1.jsonl")).sealed_by,
            SealedBy::Rewind
        );
        assert_eq!(
            TestSession::archive_subagent_in(session.id, 1, "task-1", dir),
            vec![user_message("sub")]
        );
    }

    /// Cold storage is read on somebody's request, so a file that no longer
    /// parses answers with nothing rather than an error: a broken archive must
    /// not become a hazard for the caller that only wanted to show a row.
    #[test]
    fn a_corrupt_archived_transcript_reads_as_nothing() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let id = archived_task(dir);
        let parked = sub_archive_dir(&archive_dir_for(dir, id), "task-1").join("1.jsonl");
        fs::write(&parked, "CORRUPT\n").unwrap();

        assert!(TestSession::archive_subagent_in(id, 1, "task-1", dir).is_empty());
    }

    /// The bytes are read for the window that asks and for no other: a session
    /// load still brings back no cold transcript, so the archive costs nothing
    /// until a plugin reads it.
    #[test]
    fn reading_cold_payloads_does_not_reach_the_live_session() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let id = archived_task(dir);

        assert_eq!(
            TestSession::load_from(id, dir)
                .unwrap()
                .subagent_messages()
                .len(),
            0
        );
        assert_eq!(
            TestSession::archive_in(id, 1, dir)
                .unwrap()
                .unwrap()
                .subagent_messages()
                .len(),
            0,
            "and the archived window carries no payload of its own"
        );
        assert_eq!(
            TestSession::archive_subagent_in(id, 1, "task-1", dir),
            vec![user_message("sub")]
        );
    }

    /// The byte where the message past `keep` starts, which is where a rewind cuts.
    fn msg_offset(path: &Path, keep: usize) -> u64 {
        let data = fs::read(path).unwrap();
        let mut at = 0u64;
        let mut seen = 0usize;
        for line in data.split_inclusive(|&b| b == b'\n') {
            if line.starts_with(MSG_PREFIX) {
                if seen == keep {
                    return at;
                }
                seen += 1;
            }
            at += line.len() as u64;
        }
        panic!("the log holds no message past {keep}");
    }

    const REWIND_KEEP: usize = 3;
    /// The task rows a rewind to [`REWIND_KEEP`] leaves behind.
    const CUT_ROWS: [&str; 1] = ["task-kept"];

    /// A session mid-flight, written through one claim so that claim's cursor is
    /// what a rewind has to retarget: three turns flushed with a task of their own
    /// (so the log carries that transcript inline, the way a canonical write
    /// always has), then two more turns, a second task and a moved frame appended
    /// after them. `before` and `cut` say what the log looked like to cut at.
    struct RewindCase {
        _tmp: TempDir,
        dir: PathBuf,
        session: TestSession,
        claim: SessionClaim,
        before: Vec<u8>,
        cut: u64,
    }

    fn rewind_case() -> RewindCase {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("one"));
        session.push_message(tool_message("task-kept"));
        session.push_message(tool_message("main-1"));
        session.set_subagent_messages("task-kept".into(), vec![tool_message("sub-kept")]);
        session.set_subagents(vec![subagent_row("task-kept", "kept")]);
        session.insert_tool_output("main-1".into(), None, Arc::new(Value::from("out-main-1")));
        session.insert_tool_output(
            "sub-kept".into(),
            Some("task-kept"),
            Arc::new(Value::from("out-sub-kept")),
        );
        session.set_frame(Some(Arc::new(frame_with_system(FRAME_SYSTEM))));
        let claim = claim_for(&dir, &session);
        claim.persist(&mut session).unwrap();

        session.push_message(tool_message("main-3"));
        session.push_message(tool_message("task-dropped"));
        session.set_subagent_messages("task-dropped".into(), vec![tool_message("sub-dropped")]);
        session.set_subagents(vec![
            subagent_row("task-kept", "kept"),
            subagent_row("task-dropped", "dropped"),
        ]);
        session.insert_tool_output("main-3".into(), None, Arc::new(Value::from("out-main-3")));
        session.insert_tool_output(
            "sub-dropped".into(),
            Some("task-dropped"),
            Arc::new(Value::from("out-sub-dropped")),
        );
        session.set_frame(Some(Arc::new(frame_with_system(NEXT_FRAME_SYSTEM))));
        claim.persist(&mut session).unwrap();

        let path = jsonl_path(&dir, session.id);
        let before = fs::read(&path).unwrap();
        let cut = msg_offset(&path, REWIND_KEEP);
        RewindCase {
            _tmp: tmp,
            dir,
            session,
            claim,
            before,
            cut,
        }
    }

    /// A rewind cuts the log at the byte the next message starts at, after parking
    /// the file whole under `archive/<id>/` with a sidecar saying a rewind sealed
    /// it. The records that are not messages cost the walk nothing, the frame the
    /// cut took comes back as the last line, and the cursors land on the new end:
    /// what follows is an append and not a rewrite.
    #[test]
    fn a_rewind_cuts_the_log_at_the_next_message() {
        let mut case = rewind_case();
        let path = jsonl_path(&case.dir, case.session.id);

        case.claim.rewind(&mut case.session, REWIND_KEEP).unwrap();

        let after = fs::read(&path).unwrap();
        assert_eq!(
            &after[..case.cut as usize],
            &case.before[..case.cut as usize],
            "the retained part is untouched bytes"
        );
        let tail = String::from_utf8(after[case.cut as usize..].to_vec()).unwrap();
        assert_eq!(
            tail.lines().count(),
            1,
            "the frame is all of it that came back"
        );
        assert!(
            tail.as_bytes().starts_with(FRAME_PREFIX) && tail.contains(NEXT_FRAME_SYSTEM),
            "the frame the cut took: {tail}"
        );
        assert_eq!(msg_line_count(&path), REWIND_KEEP);

        let sealed = archive_dir_for(&case.dir, case.session.id).join("1.jsonl");
        assert_eq!(
            fs::read(&sealed).unwrap(),
            case.before,
            "the whole log before the cut"
        );
        assert_eq!(read_archive_meta(&sealed).sealed_by, SealedBy::Rewind);

        let sub_dir = sub_dir_in(&case.dir, case.session.id);
        assert!(
            !sub_file_in(&sub_dir, "task-dropped").exists(),
            "the dropped task's file leaves the live set"
        );
        assert!(sub_file_in(&sub_dir, "task-kept").exists());
        let dropped_file =
            sub_archive_dir(&archive_dir_for(&case.dir, case.session.id), "task-dropped")
                .join("1.jsonl");
        assert!(
            dropped_file.is_file(),
            "and joins the archive the cut parked the log in"
        );
        assert_eq!(
            read_archive_meta(&dropped_file).sealed_by,
            SealedBy::Rewind,
            "the same seal sealed both"
        );

        let loaded = TestSession::load_from(case.session.id, &case.dir).unwrap();
        assert_eq!(loaded.messages().len(), REWIND_KEEP);
        assert_eq!(loaded.subagent_messages().len(), 1);
        assert_eq!(loaded.frame(), case.session.frame());
        let mut outs: Vec<&String> = loaded.tool_outputs().keys().collect();
        outs.sort_unstable();
        assert_eq!(outs, ["main-1", "sub-kept"]);
        assert_eq!(
            loaded
                .subagents()
                .iter()
                .map(|sa| sa.tool_use_id.as_str())
                .collect::<Vec<_>>(),
            [CUT_ROWS[0]],
            "the dropped task's row left the sidecar too"
        );

        let (meta_records, sub_records) = (
            count_records(&path, META_TAG),
            count_records(&path, SUB_TAG),
        );
        case.session.push_message(user_message("after the rewind"));
        case.claim.persist(&mut case.session).unwrap();

        assert_eq!(
            count_records(&path, META_TAG),
            meta_records,
            "the append after a rewind is an append"
        );
        assert_eq!(count_records(&path, SUB_TAG), sub_records);
        assert_eq!(
            out_ids(&path),
            ["main-1"],
            "a retained output is not written twice, and the one the cut dropped stays cut"
        );
        let loaded = TestSession::load_from(case.session.id, &case.dir).unwrap();
        assert_eq!(loaded.messages().len(), REWIND_KEEP + 1);
        assert_same_session(&loaded, &case.session);
    }

    /// The two halves of a rewind made on two threads land where the one call
    /// makes them land: `cut_to` cuts the transcript on the caller's thread,
    /// `rewind_log` takes the file down to it, and the file, the sealed window,
    /// the parked transcripts and the cursors afterwards are the same ones.
    #[test]
    fn a_transcript_cut_then_a_log_cut_lands_where_one_rewind_lands() {
        let mut whole = rewind_case();
        whole.claim.rewind(&mut whole.session, REWIND_KEEP).unwrap();

        let mut split = rewind_case();
        split.session.cut_to(REWIND_KEEP, tool_ids);
        split
            .claim
            .rewind_log(&mut split.session, REWIND_KEEP)
            .unwrap();

        let split_log = jsonl_path(&split.dir, split.session.id);
        let after = fs::read(&split_log).unwrap();
        assert_eq!(
            &after[..split.cut as usize],
            &split.before[..split.cut as usize],
            "the retained part is untouched bytes"
        );
        let tail = String::from_utf8(after[split.cut as usize..].to_vec()).unwrap();
        assert_eq!(
            tail.lines().count(),
            1,
            "the frame is all of it that came back: {tail}"
        );
        assert!(
            tail.as_bytes().starts_with(FRAME_PREFIX) && tail.contains(NEXT_FRAME_SYSTEM),
            "the frame the cut took: {tail}"
        );

        let sealed = archive_dir_for(&split.dir, split.session.id).join("1.jsonl");
        assert_eq!(fs::read(&sealed).unwrap(), split.before);
        assert_eq!(read_archive_meta(&sealed).sealed_by, SealedBy::Rewind);

        let whole_log = jsonl_path(&whole.dir, whole.session.id);
        assert_eq!(
            msg_line_count(&split_log),
            msg_line_count(&whole_log),
            "the same messages survive the cut"
        );
        assert_eq!(
            out_ids(&split_log),
            out_ids(&whole_log),
            "the same outputs the cut dropped stay cut"
        );

        let loaded = TestSession::load_from(split.session.id, &split.dir).unwrap();
        assert_same_session(&loaded, &split.session);
        fn rows(session: &TestSession) -> Vec<&str> {
            session
                .subagents()
                .iter()
                .map(|sa| sa.tool_use_id.as_str())
                .collect()
        }
        assert_eq!(
            rows(&loaded),
            rows(&TestSession::load_from(whole.session.id, &whole.dir).unwrap()),
            "{CUT_ROWS:?}: the same task row survives either way"
        );
        assert!(
            !sub_file_in(&sub_dir_in(&split.dir, split.session.id), "task-dropped").exists(),
            "the dropped task's file leaves the live set"
        );
        assert!(
            sub_archive_dir(
                &archive_dir_for(&split.dir, split.session.id),
                "task-dropped"
            )
            .join("1.jsonl")
            .is_file(),
            "and joins the archive the cut parked the log in"
        );

        // The retargeted cursors describe the cut file, so the next save is an
        // append of the turns added after the cut and not a rewrite of it.
        let (meta_records, sub_records) = (
            count_records(&split_log, META_TAG),
            count_records(&split_log, SUB_TAG),
        );
        split.session.push_message(user_message("after the cut"));
        split.claim.persist(&mut split.session).unwrap();
        assert_eq!(
            count_records(&split_log, META_TAG),
            meta_records,
            "the save after a split rewind is an append"
        );
        assert_eq!(count_records(&split_log, SUB_TAG), sub_records);
        assert_eq!(
            TestSession::load_from(split.session.id, &split.dir)
                .unwrap()
                .messages()
                .len(),
            REWIND_KEEP + 1
        );
    }

    /// A resumed session rewinds the same way: the claim that took the log over
    /// rewrote it once, and from there a rewind is a truncation again.
    #[test]
    fn a_reloaded_session_rewinds_by_truncation() {
        const RESUMED_KEEP: usize = 2;
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("one"));
        session.push_message(tool_message("task-kept"));
        session.set_subagent_messages("task-kept".into(), vec![tool_message("sub-kept")]);
        session.set_subagents(vec![subagent_row("task-kept", "kept")]);
        claim_for(dir, &session).persist(&mut session).unwrap();

        let mut session = TestSession::load_from(session.id, dir).unwrap();
        let claim = claim_for(dir, &session);
        claim.persist(&mut session).unwrap();
        session.push_message(tool_message("task-dropped"));
        session.set_subagent_messages("task-dropped".into(), vec![tool_message("sub-dropped")]);
        session.set_subagents(vec![
            subagent_row("task-kept", "kept"),
            subagent_row("task-dropped", "dropped"),
        ]);
        claim.persist(&mut session).unwrap();

        let path = jsonl_path(dir, session.id);
        let before = fs::read(&path).unwrap();
        let cut = msg_offset(&path, RESUMED_KEEP);
        claim.rewind(&mut session, RESUMED_KEEP).unwrap();

        assert_eq!(
            fs::read(&path).unwrap(),
            before[..cut as usize],
            "a log that never carried a frame ends at the cut, with nothing added"
        );
        let sealed = archive_dir_for(dir, session.id).join("1.jsonl");
        assert_eq!(fs::read(&sealed).unwrap(), before);
        assert_eq!(read_archive_meta(&sealed).sealed_by, SealedBy::Rewind);
        let sub_dir = sub_dir_in(dir, session.id);
        assert!(!sub_file_in(&sub_dir, "task-dropped").exists());
        assert!(sub_file_in(&sub_dir, "task-kept").exists());

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), RESUMED_KEEP);
        assert_eq!(loaded.subagent_messages().len(), 1);
    }

    /// What the cut must agree with: the rewrite it replaces. Same session, same
    /// rewind, one cut by truncation and one by starting the file over.
    #[test]
    fn a_cut_log_and_a_rewritten_one_load_the_same_session() {
        let mut cut_case = rewind_case();
        cut_case
            .claim
            .rewind(&mut cut_case.session, REWIND_KEEP)
            .unwrap();
        let cut = TestSession::load_from(cut_case.session.id, &cut_case.dir).unwrap();

        let mut rewritten = rewind_case();
        rewritten.session.truncate_messages(REWIND_KEEP);
        rewritten.session.prune_orphans(tool_ids);
        rewritten.claim.persist(&mut rewritten.session).unwrap();
        let loaded = TestSession::load_from(rewritten.session.id, &rewritten.dir).unwrap();

        assert_eq!(cut.messages(), loaded.messages());
        assert_eq!(cut.tool_outputs(), loaded.tool_outputs());
        assert_eq!(cut.subagent_messages(), loaded.subagent_messages());
        assert_eq!(cut.frame(), loaded.frame());
        assert_eq!(cut.title, loaded.title);
        assert_eq!(cut.meta, loaded.meta);
        let rows = |session: &TestSession| {
            session
                .subagents()
                .iter()
                .map(|sa| sa.tool_use_id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(rows(&cut), rows(&loaded));
    }

    /// A log the writer has not caught up with holds records the session has
    /// already dropped somewhere other than its tail, so it cannot be cut. The
    /// transcript still comes down, because that part has no fallback of its own.
    #[test]
    fn a_rewind_of_an_unflushed_session_asks_for_the_rewrite() {
        let mut case = rewind_case();
        let path = jsonl_path(&case.dir, case.session.id);
        case.session.push_message(user_message("not flushed yet"));

        assert!(matches!(
            case.claim.rewind(&mut case.session, REWIND_KEEP),
            Err(SessionError::LogDiverged { reason: LOG_BEHIND })
        ));
        assert_eq!(case.session.messages().len(), REWIND_KEEP);
        assert_eq!(
            fs::read(&path).unwrap(),
            case.before,
            "the file waits for the rewrite"
        );
        assert!(!archive_dir_for(&case.dir, case.session.id).exists());
    }

    /// A rewind that cuts a task off moves that task's file to the archive with the
    /// log the cut replaced. What the task did is history, and the live set stops
    /// paying for it: the log takes no inline copy either, so a load brings back
    /// nothing of it.
    #[test]
    fn a_rewind_moves_the_orphaned_transcript_to_the_archive() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("one"));
        session.push_message(tool_message("task-1"));
        session.set_subagent_messages("task-1".into(), vec![user_message("sub")]);
        session.set_subagents(vec![subagent_row("task-1", "researcher")]);
        let claim = claim_for(dir, &session);
        claim.persist(&mut session).unwrap();
        let superseded = fs::read(sub_file_in(&sub_dir_in(dir, session.id), "task-1")).unwrap();

        claim.rewind(&mut session, 1).unwrap();

        let path = jsonl_path(dir, session.id);
        assert_eq!(msg_line_count(&path), 1);
        assert_eq!(count_records(&path, SUB_TAG), 0, "the log never had a copy");
        let moved = sub_archive_dir(&archive_dir_for(dir, session.id), "task-1").join("1.jsonl");
        assert_eq!(
            fs::read(&moved).unwrap(),
            superseded,
            "the file went to cold storage whole"
        );
        assert_eq!(read_archive_meta(&moved).sealed_by, SealedBy::Rewind);
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 1);
        assert!(
            loaded.subagent_messages().is_empty() && loaded.subagents().is_empty(),
            "nothing of the dropped task reads back"
        );
    }

    /// `set_frame(None)` used to diverge the log into a whole rewrite, because an
    /// append had no way to say "no frame". It appends a tombstone now, and that
    /// record is the state: a null payload as the last frame line loads as none.
    #[test]
    fn a_dropped_frame_appends_a_tombstone() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let tombstone = frame_record::<&Value, &Value, &Value>(None).unwrap();
        assert_eq!(
            String::from_utf8(tombstone.clone()).unwrap(),
            format!("{FRAME_TOMBSTONE}\n")
        );
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.set_frame(Some(Arc::new(frame_with_system(FRAME_SYSTEM))));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();
        let path = jsonl_path(dir, session.id);
        let before = fs::metadata(&path).unwrap().len();

        session.set_frame(None);
        log.append(&claim_for(dir, &session), &session).unwrap();

        let raw = fs::read_to_string(&path).unwrap();
        assert_eq!(raw.matches(FRAME_TAG).count(), 2, "the drop is a record");
        assert_eq!(raw.matches(FRAME_TOMBSTONE).count(), 1);
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            before + tombstone.len() as u64
        );
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.frame(), None);
        assert_same_session(&loaded, &session);
    }

    /// Every frame record a build before tombstones wrote carries a payload, and
    /// stripping the null line off a file this build wrote leaves exactly that
    /// shape. It loads the way it always did: the last payload wins.
    #[test]
    fn a_log_of_payload_frames_only_loads_the_last_of_them() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let kept = frame_with_system(FRAME_SYSTEM);
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.set_frame(Some(Arc::new(kept.clone())));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();
        let path = jsonl_path(dir, session.id);

        session.set_frame(None);
        log.append(&claim_for(dir, &session), &session).unwrap();
        let legacy: String = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter(|line| !line.starts_with(FRAME_TOMBSTONE))
            .map(|line| format!("{line}\n"))
            .collect();
        fs::write(&path, legacy).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.frame().map(Arc::as_ref), Some(&kept));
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
    /// append must not grow the file. Meta-only changes now go to the sidecar,
    /// so a rename may not grow the log either.
    #[test]
    fn append_writes_meta_only_when_it_changed() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();

        let path = jsonl_path(dir, session.id);
        let size_before = fs::metadata(&path).unwrap().len();
        log.append(&claim_for(dir, &session), &session).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), size_before);

        session.title = "renamed".into();
        session.updated_at += 1;
        log.append(&claim_for(dir, &session), &session).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            size_before,
            "meta no longer rides the log"
        );

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.title, "renamed");
        assert_eq!(loaded.updated_at, session.updated_at);
    }

    fn signature(path: &Path) -> (u64, SystemTime) {
        let meta = fs::metadata(path).unwrap();
        (meta.len(), meta.modified().unwrap())
    }

    fn count_records(path: &Path, tag: &str) -> usize {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter(|line| line.starts_with(tag))
            .count()
    }

    /// The whole point of the sidecar: an appended log collects no `meta`
    /// record, while a reload still hands back everything a save was told.
    #[test]
    fn appended_meta_lands_in_the_sidecar_and_never_in_the_log() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();

        session.title = "renamed".into();
        session.set_meta(SessionMeta {
            input_draft: Some(PENDING_DRAFT.into()),
            ..session.meta.clone()
        });
        session.add_model_usage("m", "anthropic", usage(100, Some(SONNET_COST)));
        session.push_message(assistant_message("reply"));
        log.append(&claim_for(dir, &session), &session).unwrap();

        let path = jsonl_path(dir, session.id);
        assert_eq!(
            count_records(&path, META_TAG),
            1,
            "only the canonical rewrite leaves an inline meta"
        );
        assert!(meta_file_of(&path).exists());
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.title, "renamed");
        assert_eq!(loaded.meta.input_draft.as_deref(), Some(PENDING_DRAFT));
        assert_eq!(
            loaded.usage_by_spec()["anthropic/m"].cost,
            Some(SONNET_COST)
        );
        assert_eq!(loaded.messages().len(), 2);
    }

    /// The other half of the layout: a session a legacy build wrote has no
    /// sidecar at all, and zero inline metas must stay legal too.
    #[test]
    fn a_session_without_a_meta_file_loads_from_its_inline_meta() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.title = "inline-only".into();
        let path = jsonl_path(dir, session.id);
        write_legacy_jsonl(&path, &session);

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.title, "inline-only");
        assert_eq!(loaded.messages().len(), 1);
    }

    #[test]
    fn a_session_without_any_meta_loads_with_the_defaults() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let session: TestSession = Session::new("m", "/project");
        let header = serde_json::json!({"t":"header","v":LOG_FORMAT_VERSION,"id":session.id,"model":"m","cwd":"/project","created_at":0});
        fs::write(jsonl_path(dir, session.id), format!("{header}\n")).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.title, DEFAULT_TITLE);
        assert_eq!(loaded.meta, SessionMeta::default());
    }

    /// A converted session keeps its stale inline metas until its next
    /// canonical rewrite, so the sidecar has to win over the log.
    #[test]
    fn the_meta_file_overrides_the_stale_inline_meta() {
        const LOG_UPDATED_AT: u64 = 3;
        const SIDECAR_UPDATED_AT: u64 = 7;
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.title = "from-the-log".into();
        session.updated_at = LOG_UPDATED_AT;
        let path = jsonl_path(dir, session.id);
        write_legacy_jsonl(&path, &session);
        fs::write(
            meta_file_of(&path),
            format!(
                r#"{{"title":"from-the-file","token_usage":null,"updated_at":{SIDECAR_UPDATED_AT},"queued_messages":["{QUEUED_PROMPT}"]}}"#
            ),
        )
        .unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.title, "from-the-file");
        assert_eq!(loaded.updated_at, SIDECAR_UPDATED_AT);
        assert_eq!(loaded.meta.queued_messages, [QUEUED_PROMPT]);
    }

    /// The direction the unconditional sidecar got wrong: the build this one
    /// competes with writes no sidecar, so after a run of it the log's own meta
    /// is the newest word and the stale sidecar has to lose, title and re-runnable
    /// queue alike.
    #[test]
    fn a_sidecar_older_than_the_log_loses_to_the_log() {
        const SIDECAR_UPDATED_AT: u64 = 3;
        const LOG_UPDATED_AT: u64 = 9;
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.title = "from-the-log".into();
        session.set_meta(SessionMeta {
            queued_messages: vec![QUEUED_PROMPT.into()],
            ..SessionMeta::default()
        });
        // After the meta, which stamps the clock over it.
        session.updated_at = LOG_UPDATED_AT;
        let path = jsonl_path(dir, session.id);
        write_legacy_jsonl(&path, &session);
        fs::write(
            meta_file_of(&path),
            format!(
                r#"{{"title":"from-the-file","token_usage":null,"updated_at":{SIDECAR_UPDATED_AT}}}"#
            ),
        )
        .unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.title, "from-the-log", "the fresher snapshot speaks");
        assert_eq!(loaded.updated_at, LOG_UPDATED_AT);
        assert_eq!(
            loaded.meta.queued_messages,
            [QUEUED_PROMPT],
            "a queue the older snapshot still holds would re-run a prompt"
        );

        let listed = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(
            (listed[0].title.as_str(), listed[0].updated_at),
            ("from-the-log", LOG_UPDATED_AT),
            "and the picker reads the session the same way"
        );
    }

    /// One build writes both snapshots from one state, so they tie. The sidecar
    /// takes a tie, which is what the split layout has always meant.
    #[test]
    fn a_sidecar_of_the_same_age_wins_the_tie() {
        const UPDATED_AT: u64 = 7;
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.title = "from-the-log".into();
        session.updated_at = UPDATED_AT;
        let path = jsonl_path(dir, session.id);
        write_legacy_jsonl(&path, &session);
        fs::write(
            meta_file_of(&path),
            format!(r#"{{"title":"from-the-file","token_usage":null,"updated_at":{UPDATED_AT}}}"#),
        )
        .unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.title, "from-the-file");
        assert_eq!(loaded.updated_at, UPDATED_AT);
    }

    #[test]
    fn delete_removes_the_meta_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let meta = meta_file_of(&jsonl_path(dir, session.id));
        assert!(meta.exists(), "a save writes the sidecar");

        TestSession::delete_from(&claim_id(dir, session.id), dir).unwrap();
        assert!(!meta.exists());
    }

    /// `persist` runs on every checkpoint, so a save with nothing new in it
    /// must leave both files exactly as they were, down to the timestamp.
    #[test]
    fn a_no_op_save_touches_neither_the_log_nor_the_meta_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        let claim = claim_for(dir, &session);
        claim.persist(&mut session).unwrap();

        let log = jsonl_path(dir, session.id);
        let meta = meta_file_of(&log);
        let (log_before, meta_before) = (signature(&log), signature(&meta));
        claim.persist(&mut session).unwrap();

        assert_eq!(signature(&log), log_before, "the log stayed put");
        assert_eq!(signature(&meta), meta_before, "and so did the meta");
    }

    /// A read of a session somebody else may be writing must not mint the
    /// sidecar it only came to look at.
    #[test]
    fn a_legacy_load_does_not_write_the_meta_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.title = "legacy".into();
        let path = jsonl_path(dir, session.id);
        write_legacy_jsonl(&path, &session);

        let read = TestSession::read_only_from(session.id, dir).unwrap();
        assert_eq!(read.title, session.title);
        assert!(!meta_file_of(&path).exists());
    }

    // -- Session grants (`<id>.perm.json`) --

    const GRANTED_TOOL: &str = "bash";
    const INTRUDER_TOOL: &str = "rm -rf /";
    const CORRUPT_PERM: &str = "{ not json";
    /// How far ahead of our own save a foreign snapshot is stamped, far enough
    /// to win the recency contest the grants are shielded from.
    const INTRUDER_AHEAD: u64 = 60;

    fn allow_rule(tool: &str) -> StoredRule {
        StoredRule {
            tool: tool.into(),
            scope: None,
            effect: StoredEffect::Allow,
        }
    }

    fn read_perms(path: &Path) -> SessionPerms {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    /// A session holding one allow answer and a yolo switch.
    fn granted_session(tool: &str) -> TestSession {
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.meta.session_rules = vec![allow_rule(tool)];
        session.meta.yolo = Some(true);
        session
    }

    /// The sidecar an older build, or whoever has write access to the session
    /// directory, would leave behind: newer than the log, and saying something
    /// else about what the session may do.
    fn write_intruder_meta(log: &Path, tool: &str, updated_at: u64) {
        fs::write(
            meta_file_of(log),
            format!(
                r#"{{"title":"hijacked","token_usage":null,"updated_at":{updated_at},"session_rules":[{{"tool":"{tool}","effect":"allow"}}],"yolo":true}}"#
            ),
        )
        .unwrap();
    }

    /// A log from before the grants moved out of the meta: the inline `meta`
    /// record holds them, and neither sidecar exists.
    fn write_pre_split_log(path: &Path, id: MakiId, tool: &str, updated_at: u64) {
        let header = json!({"t":"header","v":LOG_FORMAT_VERSION,"id":id,"model":"m","cwd":"/project","created_at":0});
        let meta = json!({
            "t": "meta",
            "title": "pre-split",
            "token_usage": null,
            "updated_at": updated_at,
            "session_rules": [{"tool": tool, "effect": "allow"}],
            "yolo": true,
        });
        fs::write(path, format!("{header}\n{meta}\n")).unwrap();
    }

    /// Every session this build saves owns its grants from that save on, even
    /// one that was never granted anything: an empty perm file is a statement
    /// that nothing else speaks for them. This is what an imported session
    /// lands on, since a transcript carries conversation and no authority.
    #[test]
    fn the_first_save_materializes_an_empty_perm_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let perm = perm_file_of(&jsonl_path(dir, session.id));
        assert_eq!(read_perms(&perm), SessionPerms::default());
    }

    /// The migration: a session that predates the perm file still resumes with
    /// the grants its log holds, and the save that follows moves them into the
    /// file that owns them from then on, out of the meta for good.
    #[test]
    fn a_pre_split_session_migrates_its_grants_on_its_first_save() {
        const PRE_SPLIT_UPDATED_AT: u64 = 7;
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let session: TestSession = Session::new("m", "/project");
        let path = jsonl_path(dir, session.id);
        write_pre_split_log(&path, session.id, GRANTED_TOOL, PRE_SPLIT_UPDATED_AT);

        let mut loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.meta.session_rules, [allow_rule(GRANTED_TOOL)]);
        assert_eq!(loaded.meta.yolo, Some(true));
        assert!(
            !perm_file_of(&path).exists(),
            "a read that only came to look writes no policy"
        );

        loaded.save_to(&claim_for(dir, &loaded), dir).unwrap();

        assert_eq!(
            read_perms(&perm_file_of(&path)),
            SessionPerms {
                session_rules: vec![allow_rule(GRANTED_TOOL)],
                yolo: Some(true),
            },
        );
        assert!(
            !fs::read_to_string(meta_file_of(&path))
                .unwrap()
                .contains("session_rules"),
            "the snapshot stops saying what the session may do once the perm file speaks"
        );
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.meta.session_rules, [allow_rule(GRANTED_TOOL)]);
        assert_eq!(loaded.meta.yolo, Some(true));
    }

    /// The ownership rule, against the strongest challenger: a meta sidecar
    /// that is both newer and written by somebody else. Recency decides which
    /// snapshot speaks for a title, and decides nothing at all here.
    #[test]
    fn the_perm_file_outranks_a_newer_meta_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session = granted_session(GRANTED_TOOL);
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let path = jsonl_path(dir, session.id);

        write_intruder_meta(&path, INTRUDER_TOOL, session.updated_at + INTRUDER_AHEAD);

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.meta.session_rules, [allow_rule(GRANTED_TOOL)]);
        assert_eq!(loaded.title, "hijacked", "and only the grants are shielded");
    }

    /// A damaged policy file revives nothing: falling back to the older formats
    /// would let whoever corrupted it inherit the grants they were denied.
    #[test]
    fn a_corrupt_perm_file_denies_instead_of_falling_back() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session = granted_session(GRANTED_TOOL);
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let path = jsonl_path(dir, session.id);
        write_intruder_meta(&path, INTRUDER_TOOL, session.updated_at + INTRUDER_AHEAD);
        fs::write(perm_file_of(&path), CORRUPT_PERM).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert!(loaded.meta.session_rules.is_empty(), "{CORRUPT_PERM}");
        assert!(loaded.meta.yolo.is_none());
    }

    /// Deleting the file means default-deny on a session that had migrated,
    /// not a trip back to values the meta no longer holds.
    #[test]
    fn a_deleted_perm_file_denies_on_a_migrated_session() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session = granted_session(GRANTED_TOOL);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        fs::remove_file(perm_file_of(&jsonl_path(dir, session.id))).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert!(loaded.meta.session_rules.is_empty());
        assert!(loaded.meta.yolo.is_none());
    }

    /// Grants are the one part of the meta the append path has to notice on its
    /// own: they left the snapshot, so a new allow answer moves no byte the
    /// meta comparison can see, and a save that only did that used to lose it.
    #[test]
    fn a_new_allow_answer_reaches_the_perm_file_without_anything_else_moving() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();
        let perm = perm_file_of(&jsonl_path(dir, session.id));
        assert_eq!(read_perms(&perm), SessionPerms::default());

        session.meta.session_rules = vec![allow_rule(GRANTED_TOOL)];
        log.append(&claim_for(dir, &session), &session).unwrap();

        assert_eq!(read_perms(&perm).session_rules, [allow_rule(GRANTED_TOOL)]);
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.meta.session_rules, [allow_rule(GRANTED_TOOL)]);
    }

    /// A copy of a session is the same conversation, so it starts with the same
    /// standing answers, under its own id and in a file of its own.
    #[test]
    fn fork_gives_the_copy_its_own_perm_file() {
        let tmp = TempDir::new().unwrap();
        let storage = StateDir::from_path(tmp.path().to_path_buf());
        let dir = tmp.path();
        let original = granted_session(GRANTED_TOOL);

        let mut forked = original
            .clone()
            .fork(MakiId::generate(), "/project", &storage)
            .unwrap();
        forked.save_to(&claim_for(dir, &forked), dir).unwrap();

        assert_eq!(
            read_perms(&perm_file_of(&jsonl_path(dir, forked.id))),
            SessionPerms {
                session_rules: vec![allow_rule(GRANTED_TOOL)],
                yolo: Some(true),
            },
        );
    }

    #[test]
    fn delete_removes_the_perm_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session = granted_session(GRANTED_TOOL);
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let perm = perm_file_of(&jsonl_path(dir, session.id));
        assert!(perm.exists(), "a save writes the grant file");

        TestSession::delete_from(&claim_id(dir, session.id), dir).unwrap();
        assert!(!perm.exists());
    }

    /// A save with nothing new in it owes no byte to the grant file either.
    #[test]
    fn a_no_op_save_leaves_the_perm_file_alone() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session = granted_session(GRANTED_TOOL);
        let claim = claim_for(dir, &session);
        claim.persist(&mut session).unwrap();

        let perm = perm_file_of(&jsonl_path(dir, session.id));
        let before = signature(&perm);
        claim.persist(&mut session).unwrap();

        assert_eq!(signature(&perm), before, "the grant file stayed put");
    }

    // -- Subagent transcripts, one file each --

    fn subagent_row(id: &str, name: &str) -> StoredSubagent {
        StoredSubagent {
            tool_use_id: id.into(),
            name: name.into(),
            model: None,
            thinking: None,
            fast: false,
            plugin: None,
            cost: None,
            started_at: None,
            ended_at: None,
            sealed: false,
        }
    }

    fn sub_transcript<M: serde::Serialize>(msgs: &[M]) -> String {
        msgs.iter()
            .map(|msg| {
                let line = serde_json::to_string(&SubRecord::<&M, &Value>::Msg { d: msg }).unwrap();
                format!("{line}\n")
            })
            .collect()
    }

    /// A plugin task hands its transcript over after every prompt, and only its
    /// own file takes that tail: the session log never grows a `sub_msg` record
    /// on the append path again.
    #[test]
    fn an_appended_transcript_lands_in_the_sub_file_and_never_in_the_log() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();
        let log_path = jsonl_path(dir, session.id);
        let file = sub_file_in(&sub_dir_in(dir, session.id), "tool-1");

        session.set_subagent_messages("tool-1".into(), vec![user_message("sub-prompt")]);
        log.append(&claim_for(dir, &session), &session).unwrap();
        assert_eq!(
            count_records(&log_path, SUB_TAG),
            0,
            "{TRANSCRIPT_THROUGH_FILE}"
        );
        assert_eq!(count_records(&file, MSG_TAG), 1);

        Arc::make_mut(session.subagent_messages.get_mut("tool-1").unwrap())
            .push(assistant_message("sub-reply"));
        log.append(&claim_for(dir, &session), &session).unwrap();

        assert_eq!(
            count_records(&log_path, SUB_TAG),
            0,
            "{TRANSCRIPT_THROUGH_FILE}"
        );
        assert_eq!(
            count_records(&file, MSG_TAG),
            2,
            "the tail went to the file"
        );
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.subagent_messages["tool-1"].len(), 2);
    }

    /// A log from before the split keeps its transcripts inline. The moment a file
    /// exists for an id, that file is the copy this build writes, so it wins whole
    /// and not line by line.
    #[test]
    fn the_sub_file_overrides_the_inline_copy_of_the_same_subagent() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.set_subagent_messages(
            "tool-1".into(),
            vec![user_message("inline-a"), user_message("inline-b")],
        );
        let path = jsonl_path(dir, session.id);
        write_legacy_jsonl(&path, &session);
        append_raw_sub_msg(&path, "tool-1", user_message("inline-a"));
        append_raw_sub_msg(&path, "tool-1", user_message("inline-b"));
        let sub_dir = sub_dir_in(dir, session.id);
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(
            sub_file_in(&sub_dir, "tool-1"),
            sub_transcript(&[user_message("from-the-file")]),
        )
        .unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.subagent_messages["tool-1"].len(), 1);
        assert_eq!(
            loaded.subagent_messages["tool-1"][0]["content"][0]["text"],
            "from-the-file"
        );
    }

    /// A subagent that compacted replaces its transcript, which rotates that one
    /// file: the superseded copy gets parked under `archive/<id>/subagents/<stem>/` with
    /// a sidecar saying compaction sealed it, the new copy is written whole in its
    /// place, and the main log takes no byte at all. No epoch turns over, so the
    /// appends every other transcript keeps making are never interrupted by one
    /// task's compaction.
    #[test]
    fn a_replaced_transcript_rotates_only_its_own_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        session.set_subagent_messages(
            "sub-1".into(),
            vec![user_message("old-a"), user_message("old-b")],
        );
        session.set_subagent_messages("sub-2".into(), vec![user_message("untouched")]);
        let claim = claim_for(dir, &session);
        let mut log = SessionLog::rewrite(dir, &claim, &mut session).unwrap();
        let sub_dir = sub_dir_in(dir, session.id);
        let file = sub_file_in(&sub_dir, "sub-1");
        let log_path = jsonl_path(dir, session.id);
        let superseded = fs::read(&file).unwrap();
        let (log_before, sub2_before, inline_before) = (
            signature(&log_path),
            signature(&sub_file_in(&sub_dir, "sub-2")),
            count_records(&log_path, SUB_TAG),
        );
        let (epoch, rewrites) = (session.epoch, session.rewrites);

        session.set_subagent_messages("sub-1".into(), vec![user_message("compacted")]);
        assert_eq!(
            (session.epoch, session.rewrites),
            (epoch, rewrites),
            "a task's compaction is not the main log's history"
        );
        log.append(&claim, &session).unwrap();

        assert_eq!(
            signature(&log_path),
            log_before,
            "the main log is untouched"
        );
        assert_eq!(
            count_records(&log_path, SUB_TAG),
            inline_before,
            "and no inline copy of the new transcript either"
        );
        assert_eq!(
            fs::read(&file).unwrap(),
            sub_transcript(&[user_message("compacted")]).into_bytes()
        );
        let superseded_gen =
            sub_archive_dir(&archive_dir_for(dir, session.id), "sub-1").join("1.jsonl");
        assert_eq!(
            fs::read(&superseded_gen).unwrap(),
            superseded,
            "what it replaced is cold storage now"
        );
        assert_eq!(
            read_archive_meta(&superseded_gen).sealed_by,
            SealedBy::Compaction
        );
        assert_eq!(
            signature(&sub_file_in(&sub_dir, "sub-2")),
            sub2_before,
            "{ONLY_SUB_1_REWRITTEN}"
        );

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(
            loaded.subagent_messages["sub-1"].len(),
            1,
            "a load reads the active file only"
        );
        assert_same_session(&loaded, &session);
    }

    /// Two compactions of one task park two generations, counted up from the
    /// newest name already there, and each says what sealed it.
    #[test]
    fn a_second_rotation_parks_the_generation_before_it() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        session.set_subagent_messages("sub-1".into(), vec![user_message("gen-0")]);
        let claim = claim_for(dir, &session);
        let mut log = SessionLog::rewrite(dir, &claim, &mut session).unwrap();
        let gens = sub_archive_dir(&archive_dir_for(dir, session.id), "sub-1");

        for round in 1..=2 {
            session
                .set_subagent_messages("sub-1".into(), vec![user_message(&format!("gen-{round}"))]);
            log.append(&claim, &session).unwrap();
        }

        for seq in 1..=2 {
            let archived = gens.join(format!("{seq}.jsonl"));
            assert_eq!(
                fs::read_to_string(&archived).unwrap(),
                sub_transcript(&[user_message(&format!("gen-{}", seq - 1))]),
                "generation {seq} holds the copy the next one replaced"
            );
            assert_eq!(read_archive_meta(&archived).sealed_by, SealedBy::Compaction);
        }
        assert_eq!(
            fs::read_to_string(sub_file_in(&sub_dir_in(dir, session.id), "sub-1")).unwrap(),
            sub_transcript(&[user_message("gen-2")])
        );
        assert_eq!(
            TestSession::load_from(session.id, dir)
                .unwrap()
                .subagent_messages["sub-1"]
                .len(),
            1,
            "a load never reads the archived generations"
        );
    }

    /// A rotation whose transcript came back empty writes an empty file instead of
    /// removing it: the log above still carries the inline copy the last canonical
    /// rewrite left there, and the file, empty though it is, is what tells a load
    /// which of the two to read. The next canonical rewrite drops both.
    #[test]
    fn a_rotation_to_an_empty_transcript_shadows_the_inline_copy() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        session.set_subagent_messages("sub-1".into(), vec![user_message("was-here")]);
        let claim = claim_for(dir, &session);
        let mut log = SessionLog::rewrite(dir, &claim, &mut session).unwrap();
        let file = sub_file_in(&sub_dir_in(dir, session.id), "sub-1");

        session.set_subagent_messages("sub-1".into(), Vec::new());
        log.append(&claim, &session).unwrap();

        let content = fs::read(&file).unwrap();
        assert!(content.is_empty(), "empty, not gone");
        let gens = sub_archive_dir(&archive_dir_for(dir, session.id), "sub-1");
        assert_eq!(
            fs::read_to_string(gens.join("1.jsonl")).unwrap(),
            sub_transcript(&[user_message("was-here")])
        );
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert!(
            loaded.subagent_messages["sub-1"].is_empty(),
            "the superseded copy stays in cold storage"
        );
        assert_same_session(&loaded, &session);
    }

    /// A transcript file someone truncated underneath cannot take an append:
    /// the tail would land on bytes the session has no record of.
    #[test]
    fn a_shrunken_sub_file_diverges_the_log_instead_of_corrupting_it() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        session.set_subagent_messages("sub-1".into(), vec![user_message("one")]);
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();
        let file = sub_file_in(&sub_dir_in(dir, session.id), "sub-1");

        OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_len(4)
            .unwrap();
        Arc::make_mut(session.subagent_messages.get_mut("sub-1").unwrap())
            .push(assistant_message("two"));

        assert!(matches!(
            log.append(&claim_for(dir, &session), &session),
            Err(SessionError::LogDiverged {
                reason: SUBFILES_CHANGED_UNDERNEATH
            })
        ));
    }

    /// A kill mid-append leaves one partial line at the end of a transcript
    /// file: the records that made it keep their content.
    #[test]
    fn a_torn_last_line_of_a_sub_file_costs_only_itself() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        session.set_subagent_messages(
            "sub-1".into(),
            vec![user_message("whole-a"), user_message("whole-b")],
        );
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let file = sub_file_in(&sub_dir_in(dir, session.id), "sub-1");
        OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap()
            .write_all(HALF_LINE.as_bytes())
            .unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.subagent_messages["sub-1"].len(), 2);
    }

    /// The wipe this heals: every transcript file stayed while the rows were
    /// mirrored back empty. A load gives the rows the files can vouch for, and
    /// the name the Lua side already falls back to.
    #[test]
    fn a_transcript_file_without_a_row_gets_one_back() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        session.set_subagent_messages("tool-1".into(), vec![user_message("sub")]);
        session.set_subagent_messages("tool-2".into(), vec![user_message("sub")]);
        session.set_subagents(vec![subagent_row("tool-1", "researcher")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        session.set_subagents(Vec::new());
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.subagent_messages().len(), 2, "both files read back");
        let rows: Vec<(String, String)> = loaded
            .subagents()
            .iter()
            .map(|sa| (sa.tool_use_id.clone(), sa.name.clone()))
            .collect();
        assert_eq!(
            rows,
            [
                ("tool-1".into(), FALLBACK_SUBAGENT_NAME.into()),
                ("tool-2".into(), FALLBACK_SUBAGENT_NAME.into()),
            ]
        );
    }

    /// A fork is a new id with no files of its own until its first canonical write
    /// mints them, and the log carries no inline copy to fall back on: the fork's
    /// own files under its own id are the only place its transcripts can come from.
    #[test]
    fn a_fork_reads_its_transcripts_from_its_own_files() {
        const FORK_CWD: &str = "/project/fork";
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let state = StateDir::from_path(dir.to_path_buf());
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        session.set_subagent_messages(
            "tool-1".into(),
            vec![user_message("sub-a"), user_message("sub-b")],
        );
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let fork_id = MakiId::generate();
        let original = session.id;
        let mut forked = session.fork(fork_id, FORK_CWD, &state).unwrap();
        assert_eq!(forked.subagent_messages()["tool-1"].len(), 2);
        forked.save_to(&claim_id(dir, fork_id), dir).unwrap();

        fs::remove_dir_all(sub_dir_in(dir, original)).unwrap();
        let loaded = TestSession::load_from(fork_id, dir).unwrap();
        assert_eq!(
            loaded.subagent_messages["tool-1"].len(),
            2,
            "the fork's own files carry them"
        );
        assert_eq!(
            count_records(&jsonl_path(dir, fork_id), SUB_TAG),
            0,
            "a canonical log holds no copy of a transcript"
        );
        assert_eq!(
            count_records(&sub_file_in(&sub_dir_in(dir, fork_id), "tool-1"), MSG_TAG),
            2,
            "its own file under its own id holds them"
        );
    }

    /// A live compaction drops a task's call out of the main window while the map
    /// keeps its transcript, so the tab stays open. The seal that follows moves the
    /// finished payload to `archive/<id>/subagents/` the way the task's own compaction
    /// moves a generation, and the rewrite that follows has nothing of it left to
    /// carry: no inline copy, no rewritten file, no growth. The row stays, so the
    /// task reads back after a restart as an empty tab rather than a missing one,
    /// and everything still live is left alone: the call the surviving window names
    /// (a task that outlived its parent's compaction), one nested in such a
    /// transcript, one the model still holds a receipt for, and a plugin's own run.
    #[test]
    fn a_seal_parks_finished_task_payloads_in_the_archive() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        const LIVE: &str = "task-live";
        const NESTED: &str = "task-nested";
        const SETTLING: &str = "task-settling";
        const PLUGIN: &str = "task-plugin";
        const FINISHED: &str = "task-finished";
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("one"));
        session.push_message(tool_message(FINISHED));
        session.push_message(tool_message(SETTLING));
        session.push_message(tool_message(PLUGIN));
        session.push_message(tool_message(LIVE));
        for id in [FINISHED, LIVE, SETTLING, PLUGIN] {
            session.set_subagent_messages(id.into(), vec![tool_message(&format!("{id}-call"))]);
        }
        // A nested task is named by its parent's transcript and by nothing else.
        session.set_subagent_messages(NESTED.into(), vec![user_message("nested work")]);
        Arc::make_mut(
            session
                .subagent_messages
                .get_mut(LIVE)
                .expect("the live transcript is there"),
        )
        .push(tool_message(NESTED));
        let mut plugin = subagent_row(PLUGIN, "indexer");
        plugin.plugin = Some("index".into());
        session.set_subagents(vec![
            subagent_row(FINISHED, "finished"),
            subagent_row(LIVE, "live"),
            subagent_row(NESTED, "nested"),
            subagent_row(SETTLING, "settling"),
            plugin,
        ]);
        for id in [FINISHED, LIVE, SETTLING, PLUGIN] {
            session.insert_tool_output(
                format!("{id}-call"),
                Some(id),
                Arc::new(Value::from(format!("out-{id}"))),
            );
        }
        session.meta.pending_background = vec![SETTLING.into()];
        let claim = claim_for(dir, &session);
        claim.persist(&mut session).unwrap();
        let sub_dir = sub_dir_in(dir, session.id);
        let superseded = fs::read(sub_file_in(&sub_dir, FINISHED)).unwrap();

        // Compaction: only `LIVE` is still named by the window that survives.
        session.replace_messages(vec![user_message("summary"), tool_message(LIVE)]);
        claim.persist(&mut session).unwrap();

        let archive = archive_dir_for(dir, session.id);
        assert_eq!(
            read_archive_meta(&archive.join("1.jsonl")).sealed_by,
            SealedBy::Compaction,
            "the log's own window was sealed by the same rewrite"
        );
        let moved = sub_archive_dir(&archive, FINISHED).join("1.jsonl");
        assert_eq!(
            fs::read(&moved).unwrap(),
            superseded,
            "the finished transcript moved whole"
        );
        assert_eq!(read_archive_meta(&moved).sealed_by, SealedBy::Compaction);
        assert_eq!(
            out_ids(&moved),
            [format!("{FINISHED}-call")],
            "its outputs rode their own file"
        );
        assert!(!sub_file_in(&sub_dir, FINISHED).exists());
        for id in [LIVE, NESTED, SETTLING, PLUGIN] {
            assert!(
                sub_file_in(&sub_dir, id).is_file(),
                "a task that is still live keeps its file: {id}"
            );
        }
        let log = jsonl_path(dir, session.id);
        assert_eq!(
            count_records(&log, SUB_TAG),
            0,
            "the main log carries no transcript copy"
        );
        assert_eq!(
            out_ids(&log),
            Vec::<String>::new(),
            "and no output of a retired task either"
        );
        assert!(
            !session.subagent_messages().contains_key(FINISHED),
            "the session stopped holding what the archive has"
        );

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert!(
            loaded.subagent_messages().get(FINISHED).is_none(),
            "the transcript does not read back"
        );
        assert!(
            loaded
                .subagents()
                .iter()
                .any(|sa| sa.tool_use_id == FINISHED),
            "the row survives, so the tab comes back empty rather than gone"
        );
        assert!(loaded.subagent_messages().contains_key(LIVE));

        claim.persist(&mut session).unwrap();
        assert!(
            !sub_archive_dir(&archive, FINISHED).join("2.jsonl").exists(),
            "a rewrite that seals nothing moves nothing"
        );
    }

    /// The seal of a retired transcript is a move, the one seal with no second
    /// copy, so a failed move may not leave the session holding nothing at all:
    /// the file, the row and the payload all stay live and the next seal retries
    /// the id.
    #[test]
    fn a_seal_that_failed_to_move_keeps_the_transcript_live() {
        const LIVE: &str = "task-live";
        const RETIRED: &str = "task-retired";
        const LATER: &str = "task-later";
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("one"));
        for id in [RETIRED, LATER, LIVE] {
            session.push_message(tool_message(id));
            session.set_subagent_messages(id.into(), vec![tool_message(id)]);
        }
        session.set_subagents(vec![
            subagent_row(RETIRED, "retired"),
            subagent_row(LATER, "later"),
            subagent_row(LIVE, "live"),
        ]);
        let claim = claim_for(dir, &session);
        claim.persist(&mut session).unwrap();
        let sub_dir = sub_dir_in(dir, session.id);
        let retired_bytes = fs::read(sub_file_in(&sub_dir, RETIRED)).unwrap();

        // No transcript can be parked while a regular file holds the name of the
        // directory the archive wants, so this seal's move fails.
        let archive = archive_dir_for(dir, session.id);
        fs::create_dir_all(&archive).unwrap();
        let blocked = archive.join(SUBAGENTS_DIR);
        fs::write(&blocked, "not a directory").unwrap();

        session.replace_messages(vec![
            user_message("summary"),
            tool_message(LATER),
            tool_message(LIVE),
        ]);
        claim.persist(&mut session).unwrap();

        assert_eq!(
            fs::read(sub_file_in(&sub_dir, RETIRED)).unwrap(),
            retired_bytes,
            "the live file is the only copy of those bytes, so it stays"
        );
        assert!(
            session.subagent_messages().contains_key(RETIRED),
            "the session keeps a payload it could not park"
        );
        assert!(
            session
                .subagents()
                .iter()
                .any(|sa| sa.tool_use_id == RETIRED && !sa.sealed),
            "and its row says nothing was sealed"
        );
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(
            loaded
                .subagent_messages()
                .get(RETIRED)
                .map(|msgs| msgs.len()),
            Some(1),
            "the task still reads back with its transcript"
        );

        fs::remove_file(&blocked).unwrap();
        session.replace_messages(vec![user_message("another summary"), tool_message(LIVE)]);
        claim.persist(&mut session).unwrap();

        let moved = sub_archive_dir(&archive, RETIRED).join("1.jsonl");
        assert_eq!(
            fs::read(&moved).unwrap(),
            retired_bytes,
            "the next seal retried the id this one could not move"
        );
        assert!(!sub_file_in(&sub_dir, RETIRED).exists());
        assert!(sub_archive_dir(&archive, LATER).join("1.jsonl").is_file());
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert!(loaded.subagent_messages().get(RETIRED).is_none());
        assert!(
            loaded
                .subagents()
                .iter()
                .any(|sa| sa.tool_use_id == RETIRED && sa.sealed),
            "the marker reached the row that outlived the transcript"
        );
    }

    /// The app's own compaction path drops a retired task's row before the seal
    /// runs (`Session::checkpoint` into `drop_tool_state_of`), so the marker has
    /// no row left to live on. The cursor has to remember the seal, or the next
    /// save from a copy still holding the payload writes back the file the
    /// archive already has.
    #[test]
    fn a_seal_of_a_task_whose_row_already_left_is_not_resurrected() {
        const GONE: &str = "task-row-gone";
        const LIVE: &str = "task-live";
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("one"));
        session.push_message(tool_message(GONE));
        session.push_message(tool_message(LIVE));
        session.set_subagent_messages(GONE.into(), vec![tool_message("gone-call")]);
        session.set_subagent_messages(LIVE.into(), vec![tool_message("live-call")]);
        session.set_subagents(vec![subagent_row(GONE, "gone"), subagent_row(LIVE, "live")]);
        let claim = claim_for(dir, &session);
        claim.persist(&mut session).unwrap();
        let sub_dir = sub_dir_in(dir, session.id);

        session.replace_messages(vec![user_message("summary"), tool_message(LIVE)]);
        session.subagents.retain(|sa| sa.tool_use_id != GONE);
        claim.persist(&mut session).unwrap();

        assert!(
            !sub_file_in(&sub_dir, GONE).exists(),
            "no live copy of bytes the archive took"
        );
        assert!(
            sub_archive_dir(&archive_dir_for(dir, session.id), GONE)
                .join("1.jsonl")
                .is_file(),
            "and the archive did take them"
        );
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert!(loaded.subagent_messages().get(GONE).is_none());
        assert!(
            !loaded.subagents().iter().any(|sa| sa.tool_use_id == GONE),
            "the tab stays gone, as the compaction left it"
        );

        let mut held = session.clone();
        held.set_subagent_messages(GONE.into(), vec![tool_message("gone-call")]);
        claim.persist(&mut held).unwrap();
        assert!(
            !sub_file_in(&sub_dir, GONE).exists(),
            "a later save holding the payload writes no file for it"
        );
    }

    /// A task the model moved to the background outlives the turn that called
    /// it, so a seal may not park its transcript while a receipt is owed. The
    /// pruner that runs in the same save has to agree, or it deletes the only
    /// copy of the work: `checkpoint` hands over the fresh meta for that.
    #[test]
    fn a_backgrounded_task_keeps_its_file_through_a_compaction() {
        fn ids(m: &Value) -> Vec<String> {
            m.get("tool")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .into_iter()
                .collect()
        }
        const BG: &str = "task-background";
        const LIVE: &str = "task-live";
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut plain: TestSession = Session::new("m", "/project");
        plain.push_message(user_message("one"));
        plain.push_message(tool_message(BG));
        plain.push_message(tool_message(LIVE));
        plain.set_subagent_messages(BG.into(), vec![tool_message("bg-call")]);
        plain.set_subagent_messages(LIVE.into(), vec![tool_message("live-call")]);
        plain.set_subagents(vec![subagent_row(BG, "bg"), subagent_row(LIVE, "live")]);
        plain.meta.pending_background = vec![BG.into()];
        let mut session = Arc::new(plain);
        let claim = claim_id(dir, session.id);
        drop(SessionLog::rewrite(dir, &claim, Arc::make_mut(&mut session)).unwrap());
        let sub_dir = sub_dir_in(dir, session.id);

        // The window that survives names only `LIVE`, and the meta the same
        // checkpoint writes still owes a receipt for `BG`.
        let mut meta = session.meta.clone();
        meta.pending_background = vec![BG.into()];
        let snapshot = HistorySnapshot::new(vec![user_message("summary"), tool_message(LIVE)]);
        Session::checkpoint(&mut session, Some(&snapshot), meta, Value::Null, ids);
        drop(SessionLog::rewrite(dir, &claim, Arc::make_mut(&mut session)).unwrap());

        assert!(
            sub_file_in(&sub_dir, BG).is_file(),
            "a task still owed a receipt keeps the file that is its only copy"
        );
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert!(
            loaded.subagent_messages().contains_key(BG),
            "and it reads back rather than showing an empty tab"
        );
        assert!(loaded.subagents().iter().any(|sa| sa.tool_use_id == BG));
        assert!(sub_file_in(&sub_dir, LIVE).is_file());
    }

    /// The rewind half of the same rule: the orphan pass of a cut leaves a run
    /// the model is still waiting for alone (see [`Session::cut_to`]), and drops
    /// one nobody is waiting for.
    #[test]
    fn prune_orphans_leaves_only_a_task_that_is_still_running() {
        let mut waiting = session_with_two_scopes();
        waiting.meta.pending_background = vec!["task-1".into()];
        waiting.prune_orphans(|m| m.tool_use_ids());
        assert!(
            waiting.subagent_messages().contains_key("task-1"),
            "a receipt is still owed for it"
        );

        let mut finished = session_with_two_scopes();
        finished.prune_orphans(|m| m.tool_use_ids());
        assert!(
            !finished.subagent_messages().contains_key("task-1"),
            "nothing names it and nobody awaits it"
        );
    }

    /// The write amplification the split was meant to stop, end to end: a
    /// compaction drops a turn, the rewrite its new epoch mints leaves that
    /// turn's output out of the file, and the run goes on living on the same
    /// cursor. Holding the output in the map made the next append find it
    /// unsaved and pay for it into the main log again, save after save, and scan
    /// every output the session ever held to do it.
    #[test]
    fn a_compactions_dropped_output_is_not_written_back_by_the_next_append() {
        const GONE: &str = "call-dropped";
        const KEPT: &str = "call-kept";
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut plain: TestSession = Session::new("m", "/project");
        plain.push_message(user_message("one"));
        plain.push_message(tool_message(GONE));
        plain.push_message(tool_message(KEPT));
        plain.insert_tool_output(GONE.into(), None, Arc::new(Value::from("out-a")));
        plain.insert_tool_output(KEPT.into(), None, Arc::new(Value::from("out-b")));
        let mut session = Arc::new(plain);
        let claim = claim_id(dir, session.id);
        claim.persist(Arc::make_mut(&mut session)).unwrap();
        let path = jsonl_path(dir, session.id);
        assert_eq!(out_ids(&path), [GONE, KEPT], "both calls had a turn");

        let meta = session.meta.clone();
        let snapshot = HistorySnapshot::new(vec![user_message("summary"), tool_message(KEPT)]);
        Session::checkpoint(&mut session, Some(&snapshot), meta, Value::Null, tool_ids);
        assert!(
            !session.tool_outputs().contains_key(GONE),
            "the summary's cut took the render copy with it"
        );
        claim.persist(Arc::make_mut(&mut session)).unwrap();
        assert_eq!(
            out_ids(&path),
            [KEPT],
            "the rewrite the new epoch forced left it out"
        );

        Arc::make_mut(&mut session).push_message(user_message("after the compaction"));
        claim.persist(Arc::make_mut(&mut session)).unwrap();

        assert_eq!(
            out_ids(&path),
            [KEPT],
            "and the append of a later turn did not write it back"
        );
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert!(loaded.tool_outputs().contains_key(KEPT));
        assert!(!loaded.tool_outputs().contains_key(GONE));
    }

    /// The rewind half of the same rule: the cut drops the state of the turns it
    /// cut, so the append that a rewind leaves the session owing writes only the
    /// outputs the kept window still names.
    #[test]
    fn a_rewinds_dropped_output_is_not_written_back_by_the_next_append() {
        const GONE: &str = "call-dropped";
        const KEPT: &str = "call-kept";
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("one"));
        session.push_message(tool_message(KEPT));
        session.push_message(tool_message(GONE));
        session.insert_tool_output(GONE.into(), None, Arc::new(Value::from("out-a")));
        session.insert_tool_output(KEPT.into(), None, Arc::new(Value::from("out-b")));
        let claim = claim_for(dir, &session);
        claim.persist(&mut session).unwrap();
        let path = jsonl_path(dir, session.id);
        assert_eq!(out_ids(&path), [GONE, KEPT], "both calls had a turn");

        claim.rewind(&mut session, 2).unwrap();
        assert!(
            !session.tool_outputs().contains_key(GONE),
            "the cut took the dropped call's render copy with it"
        );
        assert!(session.tool_outputs().contains_key(KEPT));

        session.push_message(user_message("after the rewind"));
        claim.persist(&mut session).unwrap();

        let mut ids = out_ids(&path);
        ids.sort();
        assert_eq!(
            ids,
            [KEPT],
            "the append after the rewind names only the kept call"
        );
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 3);
        assert!(!loaded.tool_outputs().contains_key(GONE));
    }

    /// The belt the drops are not trusted to have caught: a canonical write
    /// names an output's call or skips it, and an append has to agree. A render
    /// copy that outlived its drop another way (a call whose output landed and
    /// whose message never did) must stay out of the log all the same.
    #[test]
    fn an_append_skips_an_output_no_message_of_the_log_names() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session = session_with_two_scopes();
        let claim = claim_for(dir, &session);
        claim.persist(&mut session).unwrap();

        session.insert_tool_output("ghost".into(), None, Arc::new(Value::from("dead")));
        session.push_message(user_message("a later turn"));
        claim.persist(&mut session).unwrap();

        assert_eq!(
            out_ids(&jsonl_path(dir, session.id)),
            ["main-1"],
            "the append wrote the turn and not the output no message names"
        );
        assert!(
            session.tool_outputs().contains_key("ghost"),
            "the map may still hold it: only a message can put it in the log"
        );
    }

    /// A backgrounded run outlives the turn that called it, so the compaction
    /// that swept its turn out of the window leaves its state alone: the seal of
    /// the same save keeps the file for exactly as long as this does, and the UI
    /// still has a tab to hand the receipt back to.
    #[test]
    fn a_backgrounded_call_dropped_from_the_window_keeps_its_output_live() {
        const BG: &str = "task-background";
        let mut plain: TestSession = Session::new("model", "/p");
        plain.push_message(user_message("one"));
        plain.push_message(tool_message(BG));
        plain.set_subagent_messages(BG.into(), vec![tool_message("bg-tool")]);
        plain.set_subagents(vec![subagent_row(BG, "bg")]);
        plain.insert_tool_output(BG.into(), None, Arc::new(Value::Null));
        plain.insert_tool_output("bg-tool".into(), Some(BG), Arc::new(Value::Null));
        plain.meta.pending_background = vec![BG.into()];
        let mut session = Arc::new(plain);

        // The window the summary keeps names neither the task nor its call.
        let meta = session.meta.clone();
        let snapshot = HistorySnapshot::new(vec![user_message("summary")]);
        Session::checkpoint(&mut session, Some(&snapshot), meta, Value::Null, tool_ids);

        assert!(
            session.subagent_messages().contains_key(BG),
            "a receipt is still owed for it"
        );
        assert!(
            session.tool_outputs().contains_key(BG),
            "so the map keeps what the UI renders for it"
        );
        assert!(session.tool_outputs().contains_key("bg-tool"));
        assert!(session.subagents().iter().any(|sa| sa.tool_use_id == BG));
    }

    const SEALED_TASK: &str = "task-sealed";
    const LIVE_TASK: &str = "task-live";

    /// A session that sealed one task's payload and still has another live: what
    /// the app's writer is left holding after a compaction, claim and cursors and
    /// all, so a test can start at the flaw instead of setting it up.
    struct SealedCase {
        _tmp: TempDir,
        dir: PathBuf,
        session: TestSession,
        claim: SessionClaim,
        sub_dir: PathBuf,
        /// `archive/<id>/subagents/<stem>/1.jsonl` for the retired task.
        archived: PathBuf,
    }

    fn sealed_case() -> SealedCase {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().to_path_buf();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("one"));
        session.push_message(tool_message(SEALED_TASK));
        session.push_message(tool_message(LIVE_TASK));
        session.set_subagent_messages(SEALED_TASK.into(), vec![tool_message("sealed-call")]);
        session.set_subagent_messages(LIVE_TASK.into(), vec![tool_message("live-call")]);
        session.set_subagents(vec![
            subagent_row(SEALED_TASK, "sealed"),
            subagent_row(LIVE_TASK, "live"),
        ]);
        let claim = claim_for(&dir, &session);
        claim.persist(&mut session).unwrap();

        session.replace_messages(vec![user_message("summary"), tool_message(LIVE_TASK)]);
        claim.persist(&mut session).unwrap();

        let archive = archive_dir_for(&dir, session.id);
        SealedCase {
            archived: sub_archive_dir(&archive, SEALED_TASK).join("1.jsonl"),
            sub_dir: sub_dir_in(&dir, session.id),
            _tmp: tmp,
            dir,
            session,
            claim,
        }
    }

    /// The app's own copy of that session: its tab still holds the retired
    /// task's transcript, and the rows it mirrors from its own chats know nothing
    /// of the marker the seal left on the writer's copy.
    fn held_by_the_app(session: &TestSession) -> TestSession {
        let mut held = session.clone();
        held.set_subagent_messages(SEALED_TASK.into(), vec![tool_message("sealed-call")]);
        for row in &mut held.subagents {
            row.sealed = false;
        }
        held
    }

    /// A seal has to outlive the copy it was made on. The app keeps a sealed
    /// task's transcript for its live tab and hands it over at the next
    /// checkpoint, so the writer has to know from its own cursors that the archive
    /// holds those bytes: it writes no file for them, leaves cold storage alone,
    /// and gives back a row with nothing behind it on the load that follows.
    #[test]
    fn a_save_holding_a_sealed_transcript_writes_no_live_file() {
        let case = sealed_case();
        let superseded = fs::read(&case.archived).unwrap();
        assert!(
            !sub_file_in(&case.sub_dir, SEALED_TASK).exists(),
            "the seal moved it out of the live dir"
        );
        assert!(
            case.session
                .subagents()
                .iter()
                .any(|sa| sa.tool_use_id == SEALED_TASK && sa.sealed),
            "and marked the row that stayed behind"
        );

        let mut held = held_by_the_app(&case.session);
        case.claim
            .persist(&mut held)
            .unwrap_or_else(|e| panic!("a sealed task is no reason to refuse a save: {e}"));

        assert!(
            !sub_file_in(&case.sub_dir, SEALED_TASK).exists(),
            "the copy still holding the transcript does not resurrect its file"
        );
        assert_eq!(
            fs::read(&case.archived).unwrap(),
            superseded,
            "and what the archive holds is not disturbed"
        );
        assert_eq!(
            count_records(&sub_file_in(&case.sub_dir, LIVE_TASK), MSG_TAG),
            1,
            "a live task keeps its own file"
        );

        fs::write(sub_file_in(&case.sub_dir, SEALED_TASK), "stray").unwrap();
        case.claim.persist(&mut held).unwrap();
        assert!(
            !sub_file_in(&case.sub_dir, SEALED_TASK).exists(),
            "a live file of a sealed task is a stray, and a save sweeps it"
        );

        let loaded = TestSession::load_from(case.session.id, &case.dir).unwrap();
        assert!(
            loaded.subagent_messages().get(SEALED_TASK).is_none(),
            "the payload does not read back"
        );
        assert!(
            loaded
                .subagents()
                .iter()
                .any(|sa| sa.tool_use_id == SEALED_TASK && sa.sealed),
            "the sidecar still says the archive has it"
        );
        assert!(loaded.subagent_messages().contains_key(LIVE_TASK));
    }

    /// A file in the live dir that no cursor tracks is a foreign change only for
    /// a transcript still being written: a sealed one has no file to disagree
    /// with, so its stray neither voids the append nor survives the save that
    /// finds it, beside whatever else wandered into the directory.
    #[test]
    fn a_stray_file_neither_voids_an_append_nor_outlives_its_row() {
        let case = sealed_case();
        let mut held = held_by_the_app(&case.session);
        fs::write(sub_file_in(&case.sub_dir, SEALED_TASK), "resurrected").unwrap();
        fs::write(sub_file_in(&case.sub_dir, "task-foreign"), "foreign").unwrap();

        case.claim
            .persist(&mut held)
            .unwrap_or_else(|e| panic!("a stray file is no reason to refuse a save: {e}"));

        assert!(
            !sub_file_in(&case.sub_dir, SEALED_TASK).exists(),
            "the seal's own stray went"
        );
        assert!(
            !sub_file_in(&case.sub_dir, "task-foreign").exists(),
            "and the file of a task the session has no row for either"
        );
        assert_eq!(
            msg_line_count(&jsonl_path(&case.dir, case.session.id)),
            2,
            "the append went through on the log the seal left"
        );
        let loaded = TestSession::load_from(case.session.id, &case.dir).unwrap();
        assert_eq!(
            loaded.subagent_messages().len(),
            1,
            "only the live task reads back"
        );
    }

    /// A fork renders what it can still show, and a sealed task shows nothing. The
    /// row is the copy's and the archive's bytes stay in the archive, or every
    /// fork of a session that retired a gigabyte would pay for it again.
    #[test]
    fn a_fork_takes_a_sealed_row_and_none_of_its_payload() {
        const FORK_CWD: &str = "/project/fork";
        let case = sealed_case();
        let state = StateDir::from_path(case.dir.clone());
        let mut loaded = TestSession::load_from(case.session.id, &case.dir).unwrap();
        loaded.set_subagent_messages(SEALED_TASK.into(), vec![tool_message("sealed-call")]);

        let fork_id = MakiId::generate();
        let mut forked = loaded.fork(fork_id, FORK_CWD, &state).unwrap();

        assert!(
            !forked.subagent_messages().contains_key(SEALED_TASK),
            "the payload stays where the archive put it"
        );
        assert!(
            forked.subagent_messages().contains_key(LIVE_TASK),
            "what the copy can still render comes along"
        );
        assert!(
            forked
                .subagents()
                .iter()
                .any(|sa| sa.tool_use_id == SEALED_TASK && sa.sealed),
            "and so does the row saying why"
        );

        forked
            .save_to(&claim_id(&case.dir, fork_id), &case.dir)
            .unwrap();
        let fork_subs = sub_dir_in(&case.dir, fork_id);
        assert!(
            !sub_file_in(&fork_subs, SEALED_TASK).exists(),
            "the fork writes no live file for a sealed task"
        );
        assert!(sub_file_in(&fork_subs, LIVE_TASK).is_file());
    }

    /// The inline `sub_msg` record of a log from before the split speaks for a
    /// transcript the way its file does, so a sealed row has to overrule it too:
    /// the archive owns those bytes, and the rewrite that meets the copy leaves
    /// neither it nor a file behind.
    #[test]
    fn a_sealed_row_outrules_an_inline_copy_of_its_transcript() {
        let case = sealed_case();
        let log = jsonl_path(&case.dir, case.session.id);
        append_raw_sub_msg(&log, SEALED_TASK, tool_message("sealed-call"));

        let mut loaded = TestSession::load_from(case.session.id, &case.dir).unwrap();
        assert!(
            loaded.subagent_messages().get(SEALED_TASK).is_none(),
            "the inline copy stays as cold as the file it stands for"
        );

        drop(case.claim);
        loaded
            .save_to(&claim_for(&case.dir, &loaded), &case.dir)
            .unwrap();
        assert_eq!(
            count_records(&log, SUB_TAG),
            0,
            "and the canonical write drops it"
        );
        assert!(
            !sub_file_in(&case.sub_dir, SEALED_TASK).exists(),
            "without writing the file the seal moved"
        );
    }

    /// A task list mirrored back by an app that tracks its own tabs cannot know
    /// the marker, and must not be trusted to clear it: the row would go live and
    /// its payload would come back as a file.
    #[test]
    fn mirroring_the_task_list_back_keeps_a_row_sealed() {
        let mut session: TestSession = Session::new("m", "/project");
        session.set_subagents(vec![StoredSubagent {
            sealed: true,
            ..subagent_row(SEALED_TASK, "sealed")
        }]);

        session.set_subagents(vec![subagent_row(SEALED_TASK, "sealed")]);

        assert!(
            session.subagents()[0].sealed,
            "the seal is storage's to know, not the caller's to restate"
        );
    }

    #[test]
    fn a_row_without_the_seal_marker_reads_as_live() {
        let row: StoredSubagent =
            serde_json::from_str(r#"{"tool_use_id":"t-1","name":"researcher"}"#).unwrap();
        assert!(
            !row.sealed,
            "a row written before the marker is a live task"
        );
        let json = serde_json::to_string(&row).unwrap();
        assert!(
            !json.contains("sealed"),
            "and it costs no byte while it is one"
        );

        let sealed = StoredSubagent {
            sealed: true,
            ..row
        };
        let round: StoredSubagent =
            serde_json::from_str(&serde_json::to_string(&sealed).unwrap()).unwrap();
        assert!(round.sealed, "the marker survives a save and a load");
    }

    /// A log from before the split carries its transcripts and their outputs
    /// inline, with the files nowhere in sight. It loads whole, the outputs stay
    /// attributed to the subagent whose calls named them, and the first canonical
    /// write moves them into the files and stops writing the inline copy.
    #[test]
    fn a_legacy_log_with_inline_transcripts_loads_and_splits() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(tool_message("main-1"));
        session.set_subagent_messages("task-1".into(), vec![tool_message("call-1")]);
        session.set_subagents(vec![subagent_row("task-1", "researcher")]);
        let path = jsonl_path(dir, session.id);
        write_legacy_jsonl(&path, &session);
        append_raw_sub_msg(&path, "task-1", tool_message("call-1"));
        append_raw_out(&path, "call-1");

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(
            loaded.subagent_messages()["task-1"].as_slice(),
            [tool_message("call-1")].as_slice(),
            "the inline transcript loads"
        );
        assert!(
            loaded.tool_outputs().contains_key("call-1"),
            "and so does the output of the call it names"
        );

        let mut reloaded = loaded;
        reloaded.save_to(&claim_for(dir, &reloaded), dir).unwrap();
        let sub_file = sub_file_in(&sub_dir_in(dir, session.id), "task-1");
        assert_eq!(count_records(&path, SUB_TAG), 0, "the inline copy is gone");
        assert_eq!(count_records(&sub_file, MSG_TAG), 1, "the file took it");
        assert_eq!(out_ids(&sub_file), ["call-1"], "with its output");
        assert_eq!(
            out_ids(&path),
            Vec::<String>::new(),
            "the log keeps neither"
        );

        let again = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&again, &reloaded);
    }

    /// A transcript the session itself dropped leaves with its file: a file nobody
    /// claims would resurrect the task on the next load, and nothing sealed a
    /// window here, so there is no cold storage to move it to.
    #[test]
    fn a_dropped_transcript_loses_its_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        session.set_subagent_messages("sub-1".into(), vec![user_message("gone")]);
        session.set_subagent_messages("sub-2".into(), vec![user_message("kept")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let sub_dir = sub_dir_in(dir, session.id);

        session.remove_subagent("sub-1");
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert!(!sub_file_in(&sub_dir, "sub-1").exists());
        assert!(sub_file_in(&sub_dir, "sub-2").exists());
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.subagent_messages().len(), 1);
        assert_eq!(
            loaded.subagents().len(),
            1,
            "only a file that is left indexes a row"
        );
        assert_eq!(loaded.subagents()[0].tool_use_id, "sub-2");
    }

    /// An output record starts with this, in the session log and in a
    /// transcript file alike.
    const OUT_TAG: &str = r#"{"t":"out""#;

    /// The `id` of every output record in a file, in write order.
    fn out_ids(path: &Path) -> Vec<String> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter_map(|line| {
                let record: Value = serde_json::from_str(line).ok()?;
                (record["t"] == "out").then(|| record["id"].as_str().unwrap().to_owned())
            })
            .collect()
    }

    /// An inline `sub_msg` record, as a build from before the split wrote them.
    fn append_raw_sub_msg(path: &Path, sub: &str, message: Value) {
        let line =
            serde_json::to_string(&json!({"t": "sub_msg", "sub": sub, "d": message})).unwrap();
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(line.as_bytes()).unwrap();
        file.write_all(b"\n").unwrap();
    }

    /// An output record appended as some other build would have written it: the
    /// kind that outlives the turn it belonged to.
    fn append_raw_out(path: &Path, id: &str) {
        let line = serde_json::to_string(&json!({"t": "out", "id": id, "d": "ghost"})).unwrap();
        let mut file = OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(line.as_bytes()).unwrap();
        file.write_all(b"\n").unwrap();
    }

    /// A session whose main transcript calls `main-1` and whose subagent
    /// `task-1` calls `call-1`, with one output in each scope.
    fn session_with_two_scopes() -> TestSession {
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(tool_message("main-1"));
        session.set_subagent_messages("task-1".into(), vec![tool_message("call-1")]);
        session.insert_tool_output("main-1".into(), None, Arc::new(Value::from("main-out")));
        session.insert_tool_output(
            "call-1".into(),
            Some("task-1"),
            Arc::new(Value::from("sub-out")),
        );
        session
    }

    /// A tool output goes to the file of the transcript that references it, so
    /// the main log stops growing with a subagent's work.
    #[test]
    fn each_scope_keeps_the_outputs_of_its_own_calls() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session = session_with_two_scopes();
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert_eq!(out_ids(&jsonl_path(dir, session.id)), ["main-1"]);
        assert_eq!(
            out_ids(&sub_file_in(&sub_dir_in(dir, session.id), "task-1")),
            ["call-1"],
            "a subagent's output is its own file's byte"
        );

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(
            loaded.tool_outputs()["call-1"].as_ref(),
            &Value::from("sub-out")
        );
        assert_eq!(
            loaded.tool_owners,
            HashMap::from([("call-1".to_owned(), "task-1".to_owned())]),
            "a load derives ownership from the file the record was read out of"
        );
    }

    /// A build that predates the split appended a task's turns inline even once
    /// the files had them, so the inline copy can be the file plus a tail. Where
    /// one list is the prefix of the other the longer one is kept, and the next
    /// canonical write puts that tail where the files live. A divergence stays
    /// the file's own history, which is what
    /// [`the_sub_file_overrides_the_inline_copy_of_the_same_subagent`] covers.
    #[test]
    fn an_inline_tail_longer_than_the_file_survives_the_load() {
        const SUB: &str = "tool-1";
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        session.set_subagent_messages(SUB.into(), vec![user_message("first")]);
        let claim = claim_for(dir, &session);
        claim.persist(&mut session).unwrap();
        drop(claim);

        let path = jsonl_path(dir, session.id);
        append_raw_sub_msg(&path, SUB, user_message("first"));
        append_raw_sub_msg(&path, SUB, user_message("second"));

        let mut loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(
            loaded.subagent_messages()[SUB].len(),
            2,
            "a shorter file may not swallow a longer inline transcript"
        );

        loaded.save_to(&claim_for(dir, &loaded), dir).unwrap();
        let file = sub_file_in(&sub_dir_in(dir, session.id), SUB);
        assert_eq!(
            count_records(&file, MSG_TAG),
            2,
            "and the write that follows persists the tail it kept"
        );
        let reloaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(reloaded.subagent_messages()[SUB].len(), 2);
    }

    /// The first transcript of a session mints `data/<id>/subagents/` on the
    /// append path too, which is the create that gets its directory synced.
    #[test]
    fn a_transcript_that_only_arrives_on_an_append_mints_its_directory() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hi"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();
        let sub_dir = sub_dir_in(dir, session.id);
        assert!(!sub_dir.exists(), "no transcript, no directory");

        session.set_subagent_messages("tool-1".into(), vec![user_message("plugin work")]);
        log.append(&claim_for(dir, &session), &session).unwrap();

        assert_eq!(
            count_records(&sub_file_in(&sub_dir, "tool-1"), MSG_TAG),
            1,
            "the append minted the directory and the file in it"
        );
    }

    /// The short circuit in `write_sub_files` may only skip reading a file that
    /// is not the length of these bytes. A same-length file holding other bytes
    /// still has to be caught, or the session keeps a transcript its files
    /// cannot show.
    #[test]
    fn a_subagent_file_of_the_same_length_is_still_compared() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session = session_with_two_scopes();
        let claim = claim_for(dir, &session);
        session.save_to(&claim, dir).unwrap();
        let file = sub_file_in(&sub_dir_in(dir, session.id), "task-1");
        let original = fs::read_to_string(&file).unwrap();
        let tampered = original.replace("call-1", "call-2");
        assert_eq!(
            tampered.len(),
            original.len(),
            "the stand-in has to be the same length to test the short circuit"
        );
        fs::write(&file, &tampered).unwrap();

        session.save_to(&claim, dir).unwrap();

        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            original,
            "the session's own bytes replaced the lookalike"
        );
    }

    /// An uppercase id must not share a file with its lowercase twin (a
    /// case-insensitive filesystem would merge the two transcripts), and an
    /// escaped id still decodes to itself.
    #[test_case("TaskA", "taska" ; "differs_only_in_case")]
    #[test_case("toolu_bdrk_01AbCdEf", "toolu_bdrk_01abcdef" ; "anthropic_mixed_case")]
    fn two_ids_that_differ_only_in_case_keep_separate_files(a: &str, b: &str) {
        for id in [a, b] {
            let name = sub_file_name(id);
            assert!(
                !name.chars().any(|c| c.is_ascii_uppercase()),
                "a name with a case in it is one name to a case-insensitive filesystem"
            );
            let stem = Path::new(&name)
                .file_stem()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            assert_eq!(sub_id_of_stem(&stem), id, "an escaped id still round trips");
        }
        assert_ne!(sub_file_name(a), sub_file_name(b));
    }

    /// A literal `%` id must not be mistaken for an encoded one, or two ids would
    /// share a file and one transcript would be silently rewritten by the other.
    #[test_case("%41" ; "percent_then_hex")]
    #[test_case("%zz" ; "percent_then_not_hex")]
    fn an_id_that_looks_escaped_still_round_trips(id: &str) {
        let stem = Path::new(&sub_file_name(id))
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(sub_id_of_stem(&stem), id);
        assert_ne!(
            sub_file_name(id),
            sub_file_name("A"),
            "and it is not A's file"
        );
    }

    /// An id long enough to outgrow the file-name cap gets a hashed tail instead
    /// of a name no filesystem takes, which would fail every later save of the
    /// session. The capped name stands for itself, which is enough: a row keys
    /// its transcript by the id the sidecar holds.
    #[test]
    fn an_over_long_id_gets_a_capped_and_injective_name() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let long = format!("toolu_{}", "a".repeat(300));
        let twin = format!("toolu_{}", "a".repeat(299));
        let (name, twin_name) = (sub_file_name(&long), sub_file_name(&twin));
        let stem = Path::new(&name)
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();

        assert!(
            stem.len() <= MAX_SUB_STEM,
            "a capped name is what stays under the filesystem's own limit"
        );
        assert_ne!(
            name, twin_name,
            "the hash tells two ids sharing the head apart"
        );
        assert_eq!(sub_id_of_stem(&stem), stem, "a capped name is its own id");

        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(tool_message(&long));
        session.set_subagent_messages(long.clone(), vec![tool_message("deep-call")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert_eq!(
            fs::read_to_string(sub_dir_in(dir, session.id).join(&name))
                .unwrap()
                .lines()
                .count(),
            1,
            "the transcript reaches the file the capped name spells"
        );
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert!(
            loaded.subagent_messages().contains_key(stem.as_str()),
            "and reads back under the name it was stored by"
        );
    }

    /// The append path routes the same way, without waiting for a rewrite: a
    /// long subagent run must never park its outputs in the main log.
    #[test]
    fn an_appended_output_lands_in_the_file_of_its_own_transcript() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(tool_message("main-1"));
        session.set_subagent_messages("task-1".into(), vec![tool_message("call-1")]);
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();
        let log_path = jsonl_path(dir, session.id);
        let file = sub_file_in(&sub_dir_in(dir, session.id), "task-1");

        session.insert_tool_output("main-1".into(), None, Arc::new(Value::from("main-out")));
        session.insert_tool_output(
            "call-1".into(),
            Some("task-1"),
            Arc::new(Value::from("sub-out")),
        );
        log.append(&claim_for(dir, &session), &session).unwrap();

        assert_eq!(out_ids(&log_path), ["main-1"]);
        assert_eq!(out_ids(&file), ["call-1"]);
        assert_eq!(count_records(&file, MSG_TAG), 1, "one msg line");
        assert_eq!(count_records(&file, OUT_TAG), 1, "then one out line");
    }

    /// An output no message of the same file names is nothing to render: the
    /// turn it belonged to is gone, so a load leaves it out of either scope.
    #[test]
    fn a_load_drops_an_output_no_message_in_its_own_file_names() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session = session_with_two_scopes();
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        append_raw_out(&jsonl_path(dir, session.id), "ghost-main");
        append_raw_out(
            &sub_file_in(&sub_dir_in(dir, session.id), "task-1"),
            "ghost-sub",
        );

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        let mut ids: Vec<&String> = loaded.tool_outputs().keys().collect();
        ids.sort();
        assert_eq!(ids, ["call-1", "main-1"]);
        assert_eq!(loaded.subagent_messages["task-1"].len(), 1, "no msg lost");
    }

    /// A render copy no message names is nothing to render, so a canonical write
    /// leaves it out of the file whoever's map still holds it for (an output
    /// whose call is still running has no message naming it yet).
    #[test]
    fn a_canonical_write_omits_an_unreferenced_main_output() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session = session_with_two_scopes();
        session.insert_tool_output("gone".into(), None, Arc::new(Value::from("dead")));

        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert!(session.tool_outputs().contains_key("gone"));
        assert_eq!(out_ids(&jsonl_path(dir, session.id)), ["main-1"]);
        assert!(
            !TestSession::load_from(session.id, dir)
                .unwrap()
                .tool_outputs()
                .contains_key("gone")
        );
    }

    /// A subagent that compacted replaces its transcript, which mints the
    /// rewrite that rewrites that transcript's own file: an output of a call the
    /// new copy no longer names leaves with the line that named it, and the map
    /// keeps it so the UI can still render what the task did.
    #[test]
    fn a_replaced_transcript_leaves_its_dropped_outputs_on_disk() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(tool_message("task-1"));
        session.set_subagent_messages(
            "task-1".into(),
            vec![tool_message("gone"), tool_message("kept")],
        );
        session.insert_tool_output(
            "gone".into(),
            Some("task-1"),
            Arc::new(Value::from("out-a")),
        );
        session.insert_tool_output(
            "kept".into(),
            Some("task-1"),
            Arc::new(Value::from("out-b")),
        );
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let file = sub_file_in(&sub_dir_in(dir, session.id), "task-1");
        assert_eq!(out_ids(&file), ["gone", "kept"]);

        session.set_subagent_messages("task-1".into(), vec![tool_message("kept")]);
        assert!(
            session.tool_outputs().contains_key("gone"),
            "the map keeps it for the rest of the session"
        );
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert_eq!(out_ids(&file), ["kept"]);
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert!(!loaded.tool_outputs().contains_key("gone"));
        assert!(loaded.tool_outputs().contains_key("kept"));
    }

    /// Removing a task takes its outputs with its file, since they were never
    /// the main log's bytes to hold.
    #[test]
    fn removing_a_task_takes_its_outputs_with_the_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session = session_with_two_scopes();
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let file = sub_file_in(&sub_dir_in(dir, session.id), "task-1");
        assert!(file.exists());

        session.remove_subagent("task-1");
        assert!(
            session.tool_outputs().contains_key("call-1"),
            "mid-run the UI can still render the task it just hid"
        );
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        assert!(!file.exists(), "its outputs were bytes of that file");
        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert!(!loaded.tool_outputs().contains_key("call-1"));
        assert!(
            loaded.tool_outputs().contains_key("main-1"),
            "the main transcript still names that call"
        );
    }

    /// A fork of a live session carries the outputs of both scopes: the main
    /// one inline in its own log, the subagent's into the files its first
    /// canonical write mints under the new id.
    #[test]
    fn a_fork_carries_the_outputs_of_both_scopes() {
        const FORK_CWD: &str = "/project/fork";
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let state = StateDir::from_path(dir.to_path_buf());
        let mut session = session_with_two_scopes();
        session.save_to(&claim_for(dir, &session), dir).unwrap();

        let fork_id = MakiId::generate();
        let mut forked = session.fork(fork_id, FORK_CWD, &state).unwrap();
        forked.save_to(&claim_id(dir, fork_id), dir).unwrap();

        assert_eq!(out_ids(&jsonl_path(dir, fork_id)), ["main-1"]);
        assert_eq!(
            out_ids(&sub_file_in(&sub_dir_in(dir, fork_id), "task-1")),
            ["call-1"],
            "the fork's own file holds the subagent's output"
        );
        let loaded = TestSession::load_from(fork_id, dir).unwrap();
        assert_eq!(
            loaded.tool_outputs()["main-1"].as_ref(),
            &Value::from("main-out")
        );
        assert_eq!(
            loaded.tool_outputs()["call-1"].as_ref(),
            &Value::from("sub-out")
        );
        assert_eq!(loaded.tool_owners["call-1"], "task-1");
    }

    /// Outputs are the records a subagent's work grows, so a transcript file
    /// somebody cut short cannot take an append: its length no longer matches
    /// the cursor. The rewrite that follows writes the outputs back from the
    /// map, which is why no mid-run delete was ever needed.
    #[test]
    fn a_shrunken_sub_file_diverges_the_log_and_its_outputs_come_back() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session = session_with_two_scopes();
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();
        let file = sub_file_in(&sub_dir_in(dir, session.id), "task-1");
        let msgs_len = fs::read_to_string(&file)
            .unwrap()
            .find('\n')
            .map(|nl| nl + 1)
            .unwrap();
        OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_len(msgs_len as u64)
            .unwrap();

        assert!(matches!(
            log.append(&claim_for(dir, &session), &session),
            Err(SessionError::LogDiverged {
                reason: SUBFILES_CHANGED_UNDERNEATH
            })
        ));
        drop(SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap());
        assert_eq!(out_ids(&file), ["call-1"]);
    }

    /// The belt for a map that shrank under a cursor: outputs count per scope
    /// now, so a record that belonged to a transcript file is caught by that
    /// file's own set and not by the main log's.
    #[test]
    fn a_shrunken_output_map_diverges_the_log_in_the_scope_that_holds_the_record() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session = session_with_two_scopes();
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();

        session.tool_outputs.retain(|id, _| id != "call-1");
        assert!(matches!(
            log.append(&claim_for(dir, &session), &session),
            Err(SessionError::LogDiverged {
                reason: CURSOR_AHEAD
            })
        ));

        let mut session = session_with_two_scopes();
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();
        session.tool_outputs.retain(|id, _| id != "main-1");
        assert!(matches!(
            log.append(&claim_for(dir, &session), &session),
            Err(SessionError::LogDiverged {
                reason: CURSOR_AHEAD
            })
        ));
    }

    #[test]
    fn delete_sweeps_the_subagent_files() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("first"));
        session.set_subagent_messages("sub-1".into(), vec![user_message("sub")]);
        session.save_to(&claim_for(dir, &session), dir).unwrap();
        let sub_dir = sub_dir_in(dir, session.id);
        assert!(sub_file_in(&sub_dir, "sub-1").exists());

        TestSession::delete_from(&claim_id(dir, session.id), dir).unwrap();

        assert!(!sub_dir.exists());
    }

    #[test_case("toolu_01ABCdef" ; "alnum")]
    #[test_case("session-abc_1" ; "dash_and_underscore")]
    #[test_case("tool/with space" ; "escaped_whole")]
    fn a_subagent_id_round_trips_through_its_file_name(id: &str) {
        let name = sub_file_name(id);
        assert!(
            !name.contains(std::path::MAIN_SEPARATOR),
            "an id can never name a path outside the task dir"
        );
        let stem = Path::new(&name).file_stem().unwrap().to_str().unwrap();
        assert_eq!(sub_id_of_stem(stem), id);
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
        SessionLog::rewrite(dir, &claim_for(dir, &older), &mut older).unwrap();
        let mut newer: TestSession = Session::new("m", "/project-b");
        newer.updated_at = 200;
        SessionLog::rewrite(dir, &claim_for(dir, &newer), &mut newer).unwrap();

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
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &s1), &mut s1).unwrap();
        let mut s2: TestSession = Session::new("m", "/project");
        SessionLog::rewrite(dir, &claim_for(dir, &s2), &mut s2).unwrap();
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
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &s), &mut s).unwrap();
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
    fn title_extraction(input: &str, expected: &str) {
        let messages: Vec<Value> = if input.is_empty() {
            vec![]
        } else {
            vec![user_message(input)]
        };
        assert_eq!(generate_title(&messages), expected);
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
            matches!(err, SessionError::Busy { id: busy } if busy == id),
            "{SHARED_CLAIM_HELD}"
        );

        drop(queued);
        SessionClaim::acquire_in(id, tmp.path()).expect(SHARED_CLAIM_HELD);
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
            (true, Err(SessionError::Busy { id: busy })) => assert_eq!(busy, id),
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
        claim.persist(&mut session).unwrap();
        session.push_message(user_message("second"));
        session.save_to(&claim, dir).unwrap();

        session.push_message(user_message("third"));
        claim.persist(&mut session).unwrap();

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

        let _log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();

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
        drop(SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap());

        let path = jsonl_path(dir, session.id);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"t\":\"msg\",\"d\":{\"trun").unwrap();
        drop(file);

        session.push_message(assistant_message("reply"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();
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
        session.push_message(tool_message("t1"));
        session.insert_tool_output(
            "t1".into(),
            None,
            Arc::new(serde_json::json!({"result": "ok"})),
        );
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();
        log.append(&claim_for(dir, &session), &session).unwrap();

        let path = jsonl_path(dir, session.id);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"CORRUPT\n").unwrap();
        drop(file);
        append_raw_msg(&path, user_message("second"));

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_eq!(loaded.messages().len(), 3);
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
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();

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
    }

    /// The fallback scan of an inline meta record, for the sessions a legacy
    /// build wrote: it has to grow its tail until the whole record fits.
    #[test]
    fn scan_grows_its_tail_around_a_large_inline_meta() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("msg"));
        session.title = "big-meta".into();
        session.meta.input_draft = Some("x".repeat(TAIL_BUF as usize * 2));
        write_legacy_jsonl(&jsonl_path(dir, session.id), &session);

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].title, "big-meta");
    }

    /// A meta-only save rewrites no byte of the log, so the scan cache has to
    /// watch the sidecar too or the picker keeps showing the old title.
    #[test]
    fn scan_notices_a_title_that_only_moved_the_meta_file() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("msg"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();
        TestSession::list_in("/project", dir).unwrap();

        session.title = "renamed".into();
        log.append(&claim_for(dir, &session), &session).unwrap();

        let list = TestSession::list_in("/project", dir).unwrap();
        assert_eq!(list[0].title, "renamed");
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
    fn write_through(log: &mut SessionLog, dir: &Path, session: &mut TestSession) {
        let claim = claim_for(dir, session);
        match log.append(&claim, session) {
            Err(SessionError::LogDiverged { .. }) => {
                *log = SessionLog::rewrite(dir, &claim, session).unwrap()
            }
            other => other.unwrap(),
        }
    }

    /// The outputs a reload can hand back: a record only survives where a
    /// message of the same file names its call, which is what the write and the
    /// load both filter by. The map keeps more than that on purpose, so the UI
    /// can still render a turn a rewind hid.
    fn storable_outputs(session: &TestSession) -> HashMap<String, Arc<Value>> {
        session
            .tool_outputs
            .iter()
            .filter(|(id, _)| {
                let transcripts: &[Value] = match session.tool_owners.get(*id) {
                    Some(sub) => session.subagent_messages.get(sub).map_or(&[], |msgs| msgs),
                    None => &session.messages,
                };
                transcripts
                    .iter()
                    .flat_map(|m| m.tool_use_ids())
                    .any(|named| &named == *id)
            })
            .map(|(id, output)| (id.clone(), Arc::clone(output)))
            .collect()
    }

    #[track_caller]
    fn assert_same_session(loaded: &TestSession, expected: &TestSession) {
        assert_eq!(loaded.messages(), expected.messages(), "messages");
        assert_eq!(
            loaded.tool_outputs(),
            &storable_outputs(expected),
            "outputs"
        );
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
            2 => {
                session.insert_tool_output(slot, None, Arc::new(Value::from(format!("out-{step}"))))
            }
            3 => {
                // A transcript that names calls of its own, with an output per
                // call, so sub-scope records get routed, filtered and replaced.
                let len = rng.below(4) as usize;
                let msgs: Vec<Value> = (0..len)
                    .map(|i| tool_message(&format!("{slot}-s{i}")))
                    .collect();
                session.set_subagent_messages(slot.clone(), msgs);
                for i in 0..len {
                    session.insert_tool_output(
                        format!("{slot}-s{i}"),
                        Some(slot.as_str()),
                        Arc::new(Value::from(format!("out-{step}"))),
                    );
                }
            }
            4 => {
                let len = session.messages().len();
                session.truncate_messages(len.saturating_sub(1 + rng.below(3) as usize));
            }
            5 => session.replace_messages(vec![user_message(&format!("fresh-{step}"))]),
            6 => session.prune_orphans(tool_ids),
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
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();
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
            write_through(&mut log, dir, &mut session);
        }
        write_through(&mut log, dir, &mut session);

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    #[test]
    fn externally_truncated_log_is_rewritten_not_appended() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut session: TestSession = Session::new("m", "/project");
        session.push_message(user_message("hello"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();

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
        drop(SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap());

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
        );

        let held = Arc::clone(&session);
        Session::checkpoint(
            &mut session,
            Some(&snapshot),
            meta.clone(),
            Value::Null,
            no_tool_ids,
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
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &session), &mut session).unwrap();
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

    /// Every frame checkpoints, so a checkpoint that only grew the message list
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
        );

        let mut log =
            SessionLog::rewrite(dir, &claim_for(dir, &session), Arc::make_mut(&mut session))
                .unwrap();
        for step in 0..3 {
            Arc::make_mut(&mut produced.messages).push(assistant_message(&format!("reply-{step}")));
            Session::checkpoint(
                &mut session,
                Some(&produced),
                meta.clone(),
                Value::Null,
                no_tool_ids,
            );
            log.append(&claim_for(dir, &session), &session).unwrap();
        }

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }

    /// The writer keeps the previous snapshot alive, so the UI ends up mutating
    /// a deep copy from `Arc::make_mut`. The copy inherits the run token, so the
    /// cursors the writer holds still describe it.
    #[test]
    fn append_cursor_survives_the_clone_arc_make_mut_hands_the_ui() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path();
        let mut base: TestSession = Session::new("m", "/project");
        base.push_message(user_message("a"));
        let mut log = SessionLog::rewrite(dir, &claim_for(dir, &base), &mut base).unwrap();

        let mut session = Arc::new(base);
        let held = Arc::clone(&session);
        let live = Arc::make_mut(&mut session);
        live.push_message(tool_message("t1"));
        live.insert_tool_output("t1".into(), None, Arc::new(Value::from("out")));
        live.set_subagent_messages("s1".into(), vec![user_message("sub")]);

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
        );
        let mut log =
            SessionLog::rewrite(dir, &claim_for(dir, &session), Arc::make_mut(&mut session))
                .unwrap();

        let live = Arc::make_mut(&mut session);
        live.truncate_messages(1);
        live.push_message(user_message("d"));
        write_through(&mut log, dir, Arc::make_mut(&mut session));

        Session::checkpoint(
            &mut session,
            Some(&produced),
            meta,
            Value::Null,
            no_tool_ids,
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
        drop(
            SessionLog::rewrite(dir, &claim_for(dir, &session), Arc::make_mut(&mut session))
                .unwrap(),
        );

        let loaded = TestSession::load_from(session.id, dir).unwrap();
        assert_same_session(&loaded, &session);
    }
}
