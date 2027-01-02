//! Per-round usage rows, one JSON line per billed LLM round in
//! `sessions/usage/<id>.jsonl`.
//!
//! A session file keeps its own totals, so once a session moves to another
//! model a report cannot tell which model or which day a round belonged to.
//! These rows keep that per-round detail next to the session they bill for.
//!
//! The rows are a report's input, not the session's record: writing one never
//! fails the turn it describes, and a scan drops what it cannot read.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};
use tokio_util::task::TaskTracker;
use tracing::warn;

use crate::id::MakiId;
use crate::sessions::StoredTokenUsage;
use crate::{StorageError, now_epoch};

/// The directory under the sessions dir. The ledger has to sit one level down,
/// because a flat `sessions/<id>.usage.jsonl` reads as another session.
pub const USAGE_DIR: &str = "usage";

const LEDGER_EXT: &str = "jsonl";

/// Rounds still on their way to disk. Closed from the start, because
/// [`flush`] can only wait on a closed tracker and a closed one still takes
/// new rounds.
static WRITES: LazyLock<TaskTracker> = LazyLock::new(|| {
    let writes = TaskTracker::new();
    writes.close();
    writes
});

/// One billed round.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnUsage {
    /// Epoch seconds the round was billed at.
    pub at: u64,
    /// The project the round was billed in. A report scoped to a project reads
    /// a deleted session's rounds from here, because its session file is gone.
    pub cwd: String,
    /// The model spec the round ran on, e.g. `anthropic/claude-sonnet-4`.
    pub model: String,
    pub usage: StoredTokenUsage,
}

/// Appends the rounds of one session to its ledger file.
#[derive(Debug, Clone)]
pub struct UsageLog {
    /// The sessions dir holding the session's `<id>.jsonl` transcript.
    dir: PathBuf,
    id: MakiId,
    /// The project the session runs in. A `/cd` mid-session stores the new
    /// directory here, so every round is stamped with where it was billed.
    cwd: Arc<ArcSwap<String>>,
}

impl UsageLog {
    pub fn new(sessions_dir: PathBuf, id: MakiId, cwd: Arc<ArcSwap<String>>) -> Self {
        Self {
            dir: sessions_dir,
            id,
            cwd,
        }
    }

    /// Write one billed round on the blocking pool, so a slow disk holds up no
    /// turn. Every failure is logged and dropped: a round the ledger missed is
    /// cheaper than a turn that failed over it.
    pub fn record(&self, model: &str, usage: StoredTokenUsage) {
        let row = TurnUsage {
            at: now_epoch(),
            cwd: self.cwd.load().to_string(),
            model: model.to_owned(),
            usage,
        };
        let log = self.clone();
        WRITES.spawn_blocking(move || {
            if let Err(e) = log.append(&row) {
                warn!(error = %e, session_id = %log.id, "usage round not recorded");
            }
        });
    }

    fn path(&self) -> PathBuf {
        ledger_path(&self.dir, self.id)
    }

    fn append(&self, row: &TurnUsage) -> Result<(), StorageError> {
        let mut line = serde_json::to_string(row)?;
        line.push('\n');
        fs::create_dir_all(self.dir.join(USAGE_DIR))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path())?;
        file.write_all(line.as_bytes())?;
        Ok(file.flush()?)
    }
}

/// Waits until every round recorded so far is written. Exiting the process
/// drops the ones that are not.
pub async fn flush() {
    // A write that ended before this call may only notify now, which ends the
    // wait with later writes still pending.
    while !WRITES.is_empty() {
        WRITES.wait().await;
    }
}

/// Every session's rows, keyed by session and ordered by when each was billed.
/// A state dir that recorded no round has no rows, which is not an error.
pub fn usage_scan(sessions_dir: &Path) -> Result<HashMap<MakiId, Vec<TurnUsage>>, StorageError> {
    let mut rows: HashMap<MakiId, Vec<TurnUsage>> = HashMap::new();
    let Ok(entries) = fs::read_dir(sessions_dir.join(USAGE_DIR)) else {
        return Ok(rows);
    };
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == LEDGER_EXT)
            && let Some(id) = ledger_id(&path)
        {
            rows.entry(id).or_default().extend(read_rows(&path)?);
        }
    }
    for rows in rows.values_mut() {
        rows.sort_unstable_by_key(|row| row.at);
    }
    Ok(rows)
}

fn ledger_path(sessions_dir: &Path, id: MakiId) -> PathBuf {
    sessions_dir
        .join(USAGE_DIR)
        .join(format!("{id}.{LEDGER_EXT}"))
}

fn ledger_id(path: &Path) -> Option<MakiId> {
    path.file_stem()?.to_str()?.parse().ok()
}

fn read_rows(path: &Path) -> Result<Vec<TurnUsage>, StorageError> {
    let mut rows = Vec::new();
    for line in fs::read_to_string(path)?.lines() {
        if line.is_empty() {
            continue;
        }
        match serde_json::from_str(line) {
            Ok(row) => rows.push(row),
            // A line cut in half ends the file, not the rows above it.
            Err(e) => warn!(error = %e, path = %path.display(), "usage row not readable"),
        }
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::{TurnUsage, USAGE_DIR, UsageLog, flush, usage_scan};
    use crate::id::MakiId;
    use crate::now_epoch;
    use crate::sessions::StoredTokenUsage;
    use arc_swap::ArcSwap;
    use serde_json::Value;
    use std::fs;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::mpsc::channel;
    use tempfile::TempDir;
    use tokio::runtime::Builder;
    use tokio::task::spawn_blocking;

    const SONNET: &str = "anthropic/claude-sonnet-4";
    const GLM: &str = "zai/glm-4.6";
    const ROW_COST: f64 = 0.42;
    const INPUT_TOKENS: u64 = 11;
    const ROWS_BEFORE_TEAR: usize = 2;
    const TORN_TAIL: &str = "{\"at\":7,\"model\":\"anthropic/cu";
    const NOT_A_SESSION: &str = "notes";
    const PROJECT: &str = "/home/dev/maki";
    const OTHER_PROJECT: &str = "/other/project";
    const UNPRICED_ROW: &str = "a row with no price keeps cost out of the json";
    const EMPTY_SCAN: &str = "a state dir with no usage dir has no rows";

    fn tokens() -> StoredTokenUsage {
        StoredTokenUsage {
            input: INPUT_TOKENS,
            output: 7,
            cache_creation: 5,
            cache_read: 3,
            cost: Some(ROW_COST),
            subsidised_list_cost: None,
        }
    }

    fn row_file(dir: &Path, id: MakiId) -> PathBuf {
        dir.join(USAGE_DIR).join(format!("{id}.jsonl"))
    }

    fn log_for(tmp: &TempDir, id: MakiId) -> UsageLog {
        UsageLog::new(
            tmp.path().to_path_buf(),
            id,
            Arc::new(ArcSwap::from_pointee(PROJECT.to_owned())),
        )
    }

    #[tokio::test]
    async fn a_cwd_change_stamps_later_rounds_with_the_new_directory() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let cwd = Arc::new(ArcSwap::from_pointee(PROJECT.to_owned()));
        let log = UsageLog::new(tmp.path().to_path_buf(), id, Arc::clone(&cwd));
        log.record(SONNET, tokens());
        cwd.store(Arc::new(OTHER_PROJECT.to_owned()));
        log.record(GLM, tokens());
        flush().await;

        let rows = usage_scan(tmp.path()).unwrap().remove(&id).unwrap();
        let sonnet = rows.iter().find(|row| row.model == SONNET).unwrap();
        let glm = rows.iter().find(|row| row.model == GLM).unwrap();
        assert_eq!(sonnet.cwd, PROJECT);
        assert_eq!(glm.cwd, OTHER_PROJECT);
    }

    #[tokio::test]
    async fn recorded_round_survives_a_scan() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let before = now_epoch();
        log_for(&tmp, id).record(SONNET, tokens());
        flush().await;

        let rows = usage_scan(tmp.path()).unwrap().remove(&id).unwrap();
        let [row] = rows.as_slice() else {
            panic!("expected one row, got {}", rows.len());
        };
        assert_eq!(row.model, SONNET);
        assert_eq!(row.usage, tokens());
        assert!(row.at >= before && row.at <= now_epoch());
    }

    /// The pool's one thread is held, so a row on disk can only have been
    /// written by the caller itself.
    #[test]
    fn recording_leaves_the_disk_to_the_pool_and_flush_waits_for_it() {
        let tmp = TempDir::new().unwrap();
        let runtime = Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();

        runtime.block_on(async {
            let (release, held) = channel::<()>();
            spawn_blocking(move || held.recv());
            log_for(&tmp, MakiId::generate()).record(SONNET, tokens());
            assert!(usage_scan(tmp.path()).unwrap().is_empty());

            drop(release);
            flush().await;
            assert_eq!(usage_scan(tmp.path()).unwrap().len(), 1);
        });
    }

    #[tokio::test]
    async fn unpriced_row_keeps_cost_out_of_the_json() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        log_for(&tmp, id).record(
            SONNET,
            StoredTokenUsage {
                cost: None,
                ..tokens()
            },
        );
        flush().await;

        let raw = fs::read_to_string(row_file(tmp.path(), id)).unwrap();
        let row: Value = serde_json::from_str(raw.trim()).unwrap();
        assert!(row["usage"].get("cost").is_none(), "{UNPRICED_ROW}");
        assert_eq!(row["usage"]["input"], INPUT_TOKENS);
    }

    #[tokio::test]
    async fn torn_tail_line_keeps_the_rows_above_it() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        let log = log_for(&tmp, id);
        for _ in 0..ROWS_BEFORE_TEAR {
            log.record(SONNET, tokens());
        }
        flush().await;
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(row_file(tmp.path(), id))
            .unwrap();
        file.write_all(TORN_TAIL.as_bytes()).unwrap();

        let rows = usage_scan(tmp.path()).unwrap().remove(&id).unwrap();
        assert_eq!(rows.len(), ROWS_BEFORE_TEAR);
    }

    #[tokio::test]
    async fn scan_groups_rows_under_their_own_session() {
        let tmp = TempDir::new().unwrap();
        let first = MakiId::generate();
        let second = MakiId::generate();
        log_for(&tmp, first).record(SONNET, tokens());
        for _ in 0..ROWS_BEFORE_TEAR {
            log_for(&tmp, second).record(GLM, tokens());
        }
        flush().await;

        let all = usage_scan(tmp.path()).unwrap();
        assert_eq!(all[&first][0].model, SONNET);
        assert_eq!(all[&second].len(), ROWS_BEFORE_TEAR);
        assert!(all[&second].iter().all(|row| row.model == GLM));
    }

    #[test]
    fn scan_of_a_state_dir_with_no_ledger_is_empty() {
        let tmp = TempDir::new().unwrap();
        assert!(usage_scan(tmp.path()).unwrap().is_empty(), "{EMPTY_SCAN}");
    }

    #[tokio::test]
    async fn scan_skips_a_file_whose_stem_is_not_a_session_id() {
        let tmp = TempDir::new().unwrap();
        let id = MakiId::generate();
        log_for(&tmp, id).record(SONNET, tokens());
        flush().await;
        let stray = tmp
            .path()
            .join(USAGE_DIR)
            .join(format!("{NOT_A_SESSION}.jsonl"));
        let row = TurnUsage {
            at: 7,
            cwd: PROJECT.into(),
            model: SONNET.into(),
            usage: tokens(),
        };
        fs::write(
            &stray,
            format!("{}\n", serde_json::to_string(&row).unwrap()),
        )
        .unwrap();

        let all = usage_scan(tmp.path()).unwrap();
        assert_eq!(all.len(), 1);
        assert!(all.contains_key(&id));
    }
}
