//! Finds what a command changed in the git checkout it ran in.
//!
//! A shell command names no file it writes, so [`Snapshot`] asks git before and
//! after the call. Files that git calls clean need no copy, because `HEAD`
//! still holds their old text. Only files that are already dirty are read up
//! front. A commit, a pull or a branch switch therefore reports nothing for a
//! file that was clean on both sides.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::task::spawn_blocking;
use tokio::time::timeout;
use tracing::debug;

use crate::diff::{DiffHunk, DiffLine, compute_hunks};
use crate::tools::{FileKey, relative_path};

const GIT_MARKER: &str = ".git";
/// Every watched command waits for this twice. A checkout that needs longer is
/// not watched again.
const GIT_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_DIRTY_FILES: usize = 1000;
const MAX_FILE_BYTES: u64 = 256 * 1024;
const MAX_SNAPSHOT_BYTES: u64 = 32 * 1024 * 1024;
/// The changes are saved with the session, so one formatter run must not store
/// a copy of the whole tree.
const MAX_FILES: usize = 20;
const MAX_STORED_LINES: usize = 1000;
const MAX_STORED_BYTES: usize = 128 * 1024;

const HEAD_PREFIX: &str = "# branch.oid ";
const NO_COMMIT: &str = "(initial)";
/// Fields before the path in each `git status --porcelain=v2` entry.
const CHANGED_FIELDS: usize = 8;
const UNMERGED_FIELDS: usize = 10;
const UNTRACKED_FIELDS: usize = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeKind {
    Created,
    Updated,
    Deleted,
}

impl ChangeKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Created => "Created",
            Self::Updated => "Updated",
            Self::Deleted => "Deleted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ChangeBody {
    Text {
        added: usize,
        removed: usize,
        hunks: Vec<DiffHunk>,
        /// Hunk lines dropped to keep the session file small.
        dropped_lines: usize,
    },
    /// Binary, or too large to compare.
    Opaque,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub kind: ChangeKind,
    pub body: ChangeBody,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FileChanges {
    pub files: Vec<FileChange>,
    /// Changed files past the [`MAX_FILES`] that are listed.
    #[serde(default)]
    pub unlisted: usize,
}

impl FileChanges {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.unlisted == 0
    }

    pub fn display_text(&self) -> String {
        let mut out = String::new();
        for file in &self.files {
            let _ = writeln!(out, "{} {}", file.kind.label(), relative_path(&file.path));
            let ChangeBody::Text { hunks, .. } = &file.body else {
                continue;
            };
            for line in hunks.iter().flat_map(|hunk| &hunk.lines) {
                out.push_str(&line.text());
                out.push('\n');
            }
        }
        out
    }
}

/// Changes found during one model call, at any nesting depth. A `batch` child
/// answers to its parent and has no row of its own, so the dispatcher drains
/// these onto the model call's output.
#[derive(Clone, Default)]
pub struct CallChanges(Arc<Mutex<FileChanges>>);

impl CallChanges {
    pub fn record(&self, changes: FileChanges) {
        let mut found = self.0.lock().unwrap_or_else(|e| e.into_inner());
        found.files.extend(changes.files);
        found.unlisted += changes.unlisted;
    }

    pub fn take(&self) -> FileChanges {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl Stamp {
    fn of(meta: &fs::Metadata) -> Self {
        Self {
            modified: meta.modified().ok(),
            len: meta.len(),
        }
    }

    fn read(path: &Path) -> Option<Self> {
        fs::symlink_metadata(path).ok().map(|meta| Self::of(&meta))
    }
}

/// Which changes already have a row, shared by every call that can run at the
/// same time. Without it, an `edit` beside a running command would show up a
/// second time under the command.
#[derive(Default)]
pub struct ChangeLog {
    shown: Mutex<HashMap<FileKey, (Instant, Option<Stamp>)>>,
    slow_roots: Mutex<HashSet<PathBuf>>,
}

impl ChangeLog {
    pub fn record(&self, key: &FileKey) {
        let entry = (Instant::now(), Stamp::read(key.as_path()));
        self.shown
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone(), entry);
    }

    /// Whether the caller is the first to show the file as it is now. A write
    /// from before `since` is part of the caller's own "before" text.
    fn claim(&self, path: &Path, since: Instant) -> bool {
        let key = FileKey::new(path);
        let now = Stamp::read(key.as_path());
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        if shown
            .get(&key)
            .is_some_and(|(at, stamp)| *at >= since && *stamp == now)
        {
            return false;
        }
        shown.insert(key, (Instant::now(), now));
        true
    }

    fn is_slow(&self, root: &Path) -> bool {
        self.slow_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(root)
    }

    fn mark_slow(&self, root: &Path) {
        self.slow_roots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(root.to_path_buf());
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Content {
    /// Also stands for anything that is not a regular file.
    Absent,
    Text(String),
    Opaque(Option<Stamp>),
}

impl Content {
    fn from_bytes(bytes: Vec<u8>, stamp: Option<Stamp>) -> Self {
        if bytes.len() as u64 > MAX_FILE_BYTES || bytes.contains(&0) {
            return Self::Opaque(stamp);
        }
        String::from_utf8(bytes).map_or(Self::Opaque(stamp), Self::Text)
    }

    fn read(path: &Path, max_bytes: u64) -> Self {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => meta,
            _ => return Self::Absent,
        };
        let stamp = Some(Stamp::of(&meta));
        if meta.len() > max_bytes.min(MAX_FILE_BYTES) {
            return Self::Opaque(stamp);
        }
        match fs::read(path) {
            Ok(bytes) => Self::from_bytes(bytes, stamp),
            Err(e) if e.kind() == ErrorKind::NotFound => Self::Absent,
            Err(_) => Self::Opaque(stamp),
        }
    }
}

struct Seen {
    stamp: Option<Stamp>,
    content: Content,
}

struct Status {
    head: Option<String>,
    dirty: BTreeSet<PathBuf>,
}

/// The checkout as it was before a command ran.
pub struct Snapshot {
    root: PathBuf,
    head: Option<String>,
    dirty: BTreeMap<PathBuf, Seen>,
    taken: Instant,
    log: Arc<ChangeLog>,
}

impl Snapshot {
    /// `None` when there is nothing to compare with later: no checkout around
    /// `dir`, no git, or a tree too large or too slow to watch.
    pub async fn take(dir: &Path, log: &Arc<ChangeLog>) -> Option<Self> {
        let dir = FileKey::new(dir);
        let root = dir
            .as_path()
            .ancestors()
            .find(|dir| dir.join(GIT_MARKER).exists())?
            .to_path_buf();
        if log.is_slow(&root) {
            return None;
        }
        let taken = Instant::now();
        let Status { head, dirty } = status(&root, log).await?;
        let base = root.clone();
        let dirty = spawn_blocking(move || read_dirty(&base, dirty))
            .await
            .ok()?;
        Some(Self {
            root,
            head,
            dirty,
            taken,
            log: Arc::clone(log),
        })
    }

    pub async fn changes(self) -> FileChanges {
        let Some(after) = status(&self.root, &self.log).await else {
            return FileChanges::default();
        };
        let paths: BTreeSet<&PathBuf> = self.dirty.keys().chain(&after.dirty).collect();
        let mut pairs = Vec::new();
        let mut unlisted = 0;
        for path in paths {
            let full = self.root.join(path);
            let seen = self.dirty.get(path);
            if seen.is_some_and(|seen| seen.stamp == Stamp::read(&full)) {
                continue;
            }
            if pairs.len() == MAX_FILES {
                unlisted += usize::from(self.log.claim(&full, self.taken));
                continue;
            }
            let before = match seen {
                Some(seen) => seen.content.clone(),
                None => self.committed(path).await,
            };
            let now = Content::read(&full, MAX_FILE_BYTES);
            if before != now && self.log.claim(&full, self.taken) {
                pairs.push((full, before, now));
            }
        }
        let files = spawn_blocking(move || {
            let mut budget = Budget::default();
            pairs
                .into_iter()
                .filter_map(|(path, before, now)| compare(&path, before, now, &mut budget))
                .collect()
        })
        .await
        .unwrap_or_default();
        FileChanges { files, unlisted }
    }

    /// The text a clean file had, with the checkout's filters applied, so line
    /// endings and LFS content match what was on disk.
    async fn committed(&self, path: &Path) -> Content {
        let Some((head, path)) = self.head.as_deref().zip(path.to_str()) else {
            return Content::Absent;
        };
        let object = format!("{head}:{path}");
        let Some(size) = git(&self.root, &["cat-file", "-s", &object]).await else {
            return Content::Absent;
        };
        let size = String::from_utf8_lossy(&size).trim().parse::<u64>();
        if size.is_ok_and(|size| size > MAX_FILE_BYTES) {
            return Content::Opaque(None);
        }
        git(&self.root, &["cat-file", "--filters", &object])
            .await
            .map_or(Content::Opaque(None), |bytes| {
                Content::from_bytes(bytes, None)
            })
    }
}

async fn git(root: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new("git")
        // Refreshing the index would take the lock a user's own git may want.
        .arg("--no-optional-locks")
        .args(args)
        .current_dir(root)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = timeout(GIT_TIMEOUT, output).await.ok()?.ok()?;
    output.status.success().then_some(output.stdout)
}

async fn status(root: &Path, log: &ChangeLog) -> Option<Status> {
    let started = Instant::now();
    let args = [
        "status",
        "--porcelain=v2",
        "--branch",
        "-z",
        "--untracked-files=all",
        "--no-renames",
    ];
    let Some(output) = git(root, &args).await else {
        if started.elapsed() >= GIT_TIMEOUT {
            debug!(root = %root.display(), "git status is too slow, not watching this checkout");
            log.mark_slow(root);
        }
        return None;
    };
    let status = parse_status(&output);
    if status.dirty.len() > MAX_DIRTY_FILES {
        debug!(
            root = %root.display(),
            dirty = status.dirty.len(),
            "too many dirty files to watch"
        );
        return None;
    }
    Some(status)
}

fn parse_status(output: &[u8]) -> Status {
    let mut head = None;
    let mut dirty = BTreeSet::new();
    // A name that is not UTF-8 could not be shown or saved.
    let entries = output
        .split(|byte| *byte == 0)
        .filter_map(|entry| std::str::from_utf8(entry).ok());
    for entry in entries {
        if let Some(oid) = entry.strip_prefix(HEAD_PREFIX) {
            head = (oid != NO_COMMIT).then(|| oid.to_owned());
            continue;
        }
        let fields = match entry.as_bytes().first() {
            Some(b'1') => CHANGED_FIELDS,
            Some(b'u') => UNMERGED_FIELDS,
            Some(b'?') => UNTRACKED_FIELDS,
            _ => continue,
        };
        if let Some(path) = entry.splitn(fields + 1, ' ').nth(fields) {
            dirty.insert(PathBuf::from(path));
        }
    }
    Status { head, dirty }
}

fn read_dirty(root: &Path, paths: BTreeSet<PathBuf>) -> BTreeMap<PathBuf, Seen> {
    let mut left = MAX_SNAPSHOT_BYTES;
    paths
        .into_iter()
        .map(|path| {
            let full = root.join(&path);
            // Stamped first: a write during the read then shows as a change.
            let stamp = Stamp::read(&full);
            let content = Content::read(&full, left);
            if let Content::Text(text) = &content {
                left = left.saturating_sub(text.len() as u64);
            }
            (path, Seen { stamp, content })
        })
        .collect()
}

struct Budget {
    lines: usize,
    bytes: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            lines: MAX_STORED_LINES,
            bytes: MAX_STORED_BYTES,
        }
    }
}

impl Budget {
    fn admit(&mut self, line: &DiffLine) -> bool {
        let bytes = line.text().len();
        if self.lines == 0 || bytes > self.bytes {
            // Lines after a gap would carry wrong line numbers.
            self.lines = 0;
            return false;
        }
        self.lines -= 1;
        self.bytes -= bytes;
        true
    }

    /// Cuts `hunks` to what is left and returns how many lines went.
    fn trim(&mut self, hunks: &mut Vec<DiffHunk>) -> usize {
        let mut dropped = 0;
        for hunk in hunks.iter_mut() {
            let kept = hunk
                .lines
                .iter()
                .take_while(|line| self.admit(line))
                .count();
            dropped += hunk.lines.len() - kept;
            hunk.lines.truncate(kept);
        }
        hunks.retain(|hunk| !hunk.lines.is_empty());
        dropped
    }
}

fn compare(path: &Path, before: Content, now: Content, budget: &mut Budget) -> Option<FileChange> {
    let kind = match (&before, &now) {
        (Content::Absent, Content::Absent) => return None,
        (Content::Absent, _) => ChangeKind::Created,
        (_, Content::Absent) => ChangeKind::Deleted,
        _ => ChangeKind::Updated,
    };
    let body = match (text_of(before), text_of(now)) {
        (Some(before), Some(now)) => text_body(kind, &before, &now, budget),
        _ => ChangeBody::Opaque,
    };
    Some(FileChange {
        path: path.to_string_lossy().into_owned(),
        kind,
        body,
    })
}

fn text_of(content: Content) -> Option<String> {
    match content {
        Content::Absent => Some(String::new()),
        Content::Text(text) => Some(text),
        Content::Opaque(_) => None,
    }
}

fn text_body(kind: ChangeKind, before: &str, now: &str, budget: &mut Budget) -> ChangeBody {
    // The header says all there is to say about a deleted file.
    if kind == ChangeKind::Deleted {
        return ChangeBody::Text {
            added: 0,
            removed: before.lines().count(),
            hunks: Vec::new(),
            dropped_lines: 0,
        };
    }
    let mut hunks = compute_hunks(before, now);
    let (added, removed) = hunks.iter().flat_map(|hunk| &hunk.lines).fold(
        (0, 0),
        |(added, removed), line| match line {
            DiffLine::Added(_) => (added + 1, removed),
            DiffLine::Removed(_) => (added, removed + 1),
            DiffLine::Unchanged(_) => (added, removed),
        },
    );
    let dropped_lines = budget.trim(&mut hunks);
    ChangeBody::Text {
        added,
        removed,
        hunks,
        dropped_lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use test_case::test_case;

    const TRACKED: &str = "tracked.txt";
    const OTHER: &str = "sub dir/ünï.txt";
    const OLD: &str = "one\ntwo\nthree\n";
    const NEW: &str = "one\nTWO\nthree\nfour\n";
    const BINARY: &[u8] = &[1, 0, 2];

    struct Repo {
        dir: TempDir,
        log: Arc<ChangeLog>,
    }

    impl Repo {
        fn empty() -> Self {
            let repo = Self {
                dir: TempDir::new().unwrap(),
                log: Arc::default(),
            };
            repo.git(&["init", "-q"]);
            repo
        }

        fn with_commit() -> Self {
            let repo = Self::empty();
            repo.write(TRACKED, OLD);
            repo.commit();
            repo
        }

        fn git(&self, args: &[&str]) {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
                .args(args)
                .current_dir(self.dir.path())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }

        fn commit(&self) {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", "x"]);
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn write(&self, name: &str, content: impl AsRef<[u8]>) {
            let path = self.path(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        async fn snapshot(&self) -> Snapshot {
            Snapshot::take(self.dir.path(), &self.log).await.unwrap()
        }

        async fn changes_of(&self, command: impl FnOnce(&Self)) -> FileChanges {
            let snapshot = self.snapshot().await;
            command(self);
            snapshot.changes().await
        }
    }

    /// File name, kind, and the added and removed lines of a text change.
    type Summary = (String, ChangeKind, Option<(usize, usize)>);

    fn summary(changes: &FileChanges) -> Vec<Summary> {
        changes
            .files
            .iter()
            .map(|file| {
                let name = Path::new(&file.path).file_name().unwrap();
                let counts = match file.body {
                    ChangeBody::Text { added, removed, .. } => Some((added, removed)),
                    ChangeBody::Opaque => None,
                };
                (name.to_string_lossy().into_owned(), file.kind, counts)
            })
            .collect()
    }

    fn one(name: &str, kind: ChangeKind, counts: Option<(usize, usize)>) -> Vec<Summary> {
        let name = Path::new(name).file_name().unwrap().to_string_lossy();
        vec![(name.into_owned(), kind, counts)]
    }

    #[test_case(|r| r.write(TRACKED, NEW), TRACKED, ChangeKind::Updated, Some((2, 1)) ; "clean_file_updated")]
    #[test_case(|r| r.write(OTHER, OLD), OTHER, ChangeKind::Created, Some((3, 0)) ; "file_with_odd_name_created")]
    #[test_case(|r| fs::remove_file(r.path(TRACKED)).unwrap(), TRACKED, ChangeKind::Deleted, Some((0, 3)) ; "file_deleted")]
    #[test_case(|r| r.write(TRACKED, BINARY), TRACKED, ChangeKind::Updated, None ; "text_becomes_binary")]
    #[test_case(|r| r.write(OTHER, vec![b'a'; MAX_FILE_BYTES as usize + 1]), OTHER, ChangeKind::Created, None ; "large_file_created")]
    #[tokio::test]
    async fn a_command_on_a_clean_tree(
        command: fn(&Repo),
        name: &str,
        kind: ChangeKind,
        counts: Option<(usize, usize)>,
    ) {
        let changes = Repo::with_commit().changes_of(command).await;
        assert_eq!(summary(&changes), one(name, kind, counts));
    }

    #[tokio::test]
    async fn a_dirty_file_is_compared_with_its_text_before_the_command() {
        let repo = Repo::with_commit();
        repo.write(TRACKED, NEW);
        let changes = repo
            .changes_of(|r| r.write(TRACKED, format!("{NEW}five\n")))
            .await;
        assert_eq!(
            summary(&changes),
            one(TRACKED, ChangeKind::Updated, Some((1, 0)))
        );
    }

    #[tokio::test]
    async fn a_file_restored_to_head_is_an_update() {
        let repo = Repo::with_commit();
        repo.write(TRACKED, NEW);
        let changes = repo
            .changes_of(|r| r.git(&["checkout", "--", TRACKED]))
            .await;
        assert_eq!(
            summary(&changes),
            one(TRACKED, ChangeKind::Updated, Some((1, 2)))
        );
    }

    #[test_case(|_| {} ; "no_write")]
    #[test_case(|r| r.commit() ; "commit_of_dirty_files")]
    #[test_case(|r| r.write(TRACKED, NEW) ; "rewrite_with_equal_text")]
    #[test_case(|r| { r.write(".git/info/exclude", "ignored\n"); r.write("ignored", OLD) } ; "ignored_file")]
    #[tokio::test]
    async fn nothing_to_report(command: fn(&Repo)) {
        let repo = Repo::with_commit();
        repo.write(TRACKED, NEW);
        assert!(repo.changes_of(command).await.is_empty());
    }

    #[tokio::test]
    async fn a_repo_without_commits_is_watched() {
        let changes = Repo::empty().changes_of(|r| r.write(TRACKED, OLD)).await;
        assert_eq!(
            summary(&changes),
            one(TRACKED, ChangeKind::Created, Some((3, 0)))
        );
    }

    #[tokio::test]
    async fn no_snapshot_outside_a_checkout_or_in_a_slow_one() {
        let plain = TempDir::new().unwrap();
        assert!(
            Snapshot::take(plain.path(), &Arc::default())
                .await
                .is_none()
        );

        let repo = Repo::with_commit();
        repo.log.mark_slow(FileKey::new(repo.dir.path()).as_path());
        assert!(Snapshot::take(repo.dir.path(), &repo.log).await.is_none());
    }

    #[tokio::test]
    async fn a_change_another_call_shows_is_left_out_until_the_file_changes_again() {
        let repo = Repo::with_commit();
        let log = Arc::clone(&repo.log);
        let edit = |r: &Repo| {
            r.write(TRACKED, NEW);
            log.record(&FileKey::new(&r.path(TRACKED)));
        };
        assert!(repo.changes_of(edit).await.is_empty());

        let changes = repo.changes_of(|r| r.write(TRACKED, OLD)).await;
        assert_eq!(changes.files.len(), 1);
    }

    #[tokio::test]
    async fn two_commands_at_once_show_a_change_once() {
        let repo = Repo::with_commit();
        let (first, second) = (repo.snapshot().await, repo.snapshot().await);
        repo.write(TRACKED, NEW);
        assert_eq!(first.changes().await.files.len(), 1);
        assert!(second.changes().await.is_empty());
    }

    #[tokio::test]
    async fn files_past_the_limit_are_counted() {
        const EXTRA: usize = 3;
        let changes = Repo::with_commit()
            .changes_of(|r| {
                for i in 0..MAX_FILES + EXTRA {
                    r.write(&format!("f{i}"), OLD);
                }
            })
            .await;
        assert_eq!((changes.files.len(), changes.unlisted), (MAX_FILES, EXTRA));
    }

    #[test]
    fn stored_lines_stop_at_the_budget_but_counts_stay_whole() {
        const EXTRA: usize = 7;
        let text = "x\n".repeat(MAX_STORED_LINES + EXTRA);
        let mut budget = Budget::default();
        let body = text_body(ChangeKind::Created, "", &text, &mut budget);
        let ChangeBody::Text {
            added,
            hunks,
            dropped_lines,
            ..
        } = body
        else {
            panic!("text stays text");
        };
        assert_eq!(added, MAX_STORED_LINES + EXTRA);
        assert_eq!(hunks[0].lines.len(), MAX_STORED_LINES);
        assert_eq!(dropped_lines, EXTRA);
    }

    #[test]
    fn status_paths_keep_their_spaces() {
        let output = b"# branch.oid abc\0# branch.head main\0\
            1 .M N... 100644 100644 100644 h1 h2 a b.txt\0\
            u UU N... 1 2 3 4 h1 h2 h3 c d.txt\0? e f.txt\0! ignored\0";
        let status = parse_status(output);
        assert_eq!(status.head.as_deref(), Some("abc"));
        let expected = ["a b.txt", "c d.txt", "e f.txt"].map(PathBuf::from);
        assert_eq!(status.dirty, BTreeSet::from(expected));
    }
}
