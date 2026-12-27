use std::borrow::Cow;
#[cfg(unix)]
use std::cmp::Reverse;
use std::collections::HashMap;
use std::env;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, IsTerminal, Read, Write as _};
use std::path::Path;

use color_eyre::Result;
use color_eyre::eyre::{Context, Report, bail, eyre};
use serde::Serialize;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[cfg(unix)]
use maki_acp::router::plain_text;
use maki_agent::Transcript;
use maki_agent::agent::SessionExport;
use maki_agent::session::store_new;
use maki_protocol::LiveState;
#[cfg(unix)]
use maki_protocol::SessionSummary as HostSummary;
use maki_storage::id::MakiId;
use maki_storage::paths;
use maki_storage::sessions::{SessionClaim, SessionSummary};
use maki_storage::{StateDir, now_epoch};
use maki_ui::AppSession;

use crate::resume::parse_id;

/// Mirrors `AGE_UNITS` in the `sessions` picker plugin.
const AGE_UNITS: [(u64, &str); 6] = [
    (31_536_000, "y"),
    (2_592_000, "mo"),
    (604_800, "w"),
    (86_400, "d"),
    (3_600, "h"),
    (60, "m"),
];
const JUST_NOW: &str = "just now";
const HEADERS: [&str; 4] = ["Session ID", "Title", "Project", "Updated"];
const COLUMN_GAP: &str = "  ";
const RULE: char = '─';
const ELLIPSIS: &str = "…";
const MIN_TITLE_WIDTH: usize = 20;
const MIN_PROJECT_WIDTH: usize = 12;
const PROJECT_COLUMN: usize = 2;
const NO_SESSIONS: &str = "No sessions found";
const NO_SESSIONS_HERE: &str = "No sessions found in this directory (try --global)";
const NEEDS_TTY: &str = "refusing to delete without a terminal to confirm on, pass --force";
const CANCELLED: &str = "Cancelled";
const STDIN_MARKER: &str = "-";
const LIVE_SESSION_NOTICE: &str = "session is open in a running maki; exported as last saved";
const INVALID_TRANSCRIPT: &str = "invalid transcript";
const CONTINUE_HINT: &str = "continue with: maki -r";
const NOT_FOUND: &str = "not found";
const NEEDS_INPUT_MARK: &str = "[needs input]";
const RUNNING_MARK: &str = "[running]";
const WAITING_MARK: &str = "[waiting]";
const UNREACHABLE_MARK: &str = "[unreachable]";
const LIVE_MARK: &str = "[live]";
#[cfg(unix)]
const MILLIS_PER_SEC: u64 = 1000;

/// What `maki serve` says of the sessions it runs, by id.
pub type LiveSessions = HashMap<MakiId, Live>;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Live {
    pub state: LiveState,
    /// An ask waits and no attached client can answer it.
    pub needs_input: bool,
}

/// A stored session as `--json` prints it, with what the daemon says of it
/// when it runs there.
#[derive(Serialize)]
struct Listed<'a> {
    #[serde(flatten)]
    summary: &'a SessionSummary,
    #[serde(flatten)]
    live: Option<&'a Live>,
}

pub fn list(global: bool, json: bool, storage: &StateDir, live: &LiveSessions) -> Result<()> {
    let summaries = if global {
        AppSession::list_all(storage)
    } else {
        let cwd = env::current_dir().context("read current directory")?;
        AppSession::list(&cwd.to_string_lossy(), storage)
    }
    .context("list sessions")?;

    if json {
        let listed: Vec<Listed> = summaries
            .iter()
            .map(|summary| Listed {
                summary,
                live: live.get(&summary.id),
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string(&listed).context("serialize session summaries")?
        );
        return Ok(());
    }

    if summaries.is_empty() {
        if global {
            println!("{NO_SESSIONS}");
        } else {
            println!("{NO_SESSIONS_HERE}");
        }
        return Ok(());
    }
    let table = render_table(&marked(summaries, live), now_epoch(), terminal_budget());
    print!("{table}");
    Ok(())
}

/// What `maki attach` lists: every session a daemon keeps, newest first,
/// the ones it runs marked as `maki session list` marks them. `--json`
/// prints the daemon's own summaries.
#[cfg(unix)]
pub fn list_remote(sessions: Vec<HostSummary>, json: bool) -> Result<()> {
    if json {
        let listed = serde_json::to_string(&sessions).context("serialize session summaries")?;
        println!("{listed}");
        return Ok(());
    }
    if sessions.is_empty() {
        println!("{NO_SESSIONS}");
        return Ok(());
    }
    let mut live = LiveSessions::new();
    let mut summaries: Vec<SessionSummary> = sessions
        .into_iter()
        .filter_map(|session| {
            let id = session.id.0.parse::<MakiId>().ok()?;
            if let Some(state) = session.state {
                let needs_input = session.needs_input;
                live.insert(id, Live { state, needs_input });
            }
            Some(SessionSummary {
                id,
                title: plain_text(&session.title.unwrap_or_default()),
                cwd: plain_text(&session.cwd.to_string_lossy()),
                updated_at: session.updated_at.unwrap_or_default() / MILLIS_PER_SEC,
            })
        })
        .collect();
    summaries.sort_by_key(|summary| Reverse(summary.updated_at));
    let table = render_table(&marked(summaries, &live), now_epoch(), terminal_budget());
    print!("{table}");
    Ok(())
}

/// Titles of the sessions the daemon runs lead with what they do, so one
/// waiting for an answer stands out.
fn marked(summaries: Vec<SessionSummary>, live: &LiveSessions) -> Vec<SessionSummary> {
    summaries
        .into_iter()
        .map(|summary| match live.get(&summary.id) {
            Some(live) => SessionSummary {
                title: format!("{} {}", mark(live), summary.title),
                ..summary
            },
            None => summary,
        })
        .collect()
}

fn mark(live: &Live) -> &'static str {
    if live.needs_input {
        return NEEDS_INPUT_MARK;
    }
    match live.state {
        LiveState::Running => RUNNING_MARK,
        LiveState::RequiresAction => WAITING_MARK,
        LiveState::Unreachable => UNREACHABLE_MARK,
        LiveState::Idle | LiveState::Unknown(_) => LIVE_MARK,
    }
}

pub fn delete(session_id: &str, force: bool, storage: &StateDir) -> Result<()> {
    let id = parse_id(session_id)?;
    if !force && !confirm(id)? {
        println!("{CANCELLED}");
        return Ok(());
    }
    // Refusing to delete a session another maki is writing beats unlinking the
    // file it keeps appending to.
    let claim = SessionClaim::acquire(id, storage).context("claim session")?;
    match AppSession::delete(&claim, storage) {
        Ok(()) => println!("Deleted session {id}"),
        Err(e) if e.is_not_found() => bail!("session {session_id} not found"),
        Err(e) => return Err(e).context("delete session"),
    }
    Ok(())
}

pub fn export(session_id: &str, storage: &StateDir) -> Result<()> {
    let id = parse_id(session_id)?;
    let (json, live) = export_json(id, storage)?;
    if live {
        eprintln!("{LIVE_SESSION_NOTICE}");
    }
    writeln!(io::stdout().lock(), "{json}").context("write transcript")
}

pub fn import(file: Option<&Path>, storage: &StateDir) -> Result<()> {
    let cwd = env::current_dir().context("read current directory")?;
    let cwd = cwd.to_string_lossy();
    let id = match file.filter(|path| path != &Path::new(STDIN_MARKER)) {
        Some(path) => {
            let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
            import_from(file, &cwd, storage)?
        }
        None => import_from(io::stdin().lock(), &cwd, storage)?,
    };
    println!("{id}");
    eprintln!("{CONTINUE_HINT} {id}");
    Ok(())
}

/// Reads without a claim, so it also works for a session a running maki
/// holds, and without resolving the model, so it works for one this machine
/// cannot run. The flag says whether that session is held right now.
fn export_json(id: MakiId, storage: &StateDir) -> Result<(String, bool)> {
    let session = AppSession::read_only(id, storage).map_err(|e| {
        if e.is_not_found() {
            eyre!("session {id} {NOT_FOUND}")
        } else {
            Report::new(e).wrap_err("read session")
        }
    })?;
    let live = SessionClaim::is_held(id, storage);
    let json =
        serde_json::to_string(&SessionExport::stored(session)).context("serialize transcript")?;
    Ok((json, live))
}

fn import_from(mut reader: impl Read, cwd: &str, storage: &StateDir) -> Result<MakiId> {
    let mut document = String::new();
    reader
        .read_to_string(&mut document)
        .context("read transcript")?;
    let transcript: Transcript = serde_json::from_str(&document).context(INVALID_TRANSCRIPT)?;
    let session = transcript
        .into_session(AppSession::new("", cwd))
        .context(INVALID_TRANSCRIPT)?;
    store_new(session, storage).context("store session")
}

/// A maki that already has the session open cannot notice the delete: it holds
/// an open handle, keeps appending to the unlinked file, and loses every turn
/// after that. The `/sessions` picker asks twice for the same reason.
fn confirm(id: MakiId) -> Result<bool> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        bail!(NEEDS_TTY);
    }
    print!("Delete session {id}? [y/N] ");
    io::stdout().flush().context("prompt")?;
    let mut answer = String::new();
    stdin.read_line(&mut answer).context("read answer")?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "YES"))
}

/// Table budget when writing to a terminal. `terminal_width` answers from the
/// controlling tty even when stdout is redirected, so piped output keeps full
/// titles.
fn terminal_budget() -> Option<usize> {
    std::io::stdout()
        .is_terminal()
        .then(maki_ui::terminal_width)
        .flatten()
        .map(usize::from)
}

fn age(updated_at: u64, now: u64) -> String {
    let secs = now.saturating_sub(updated_at);
    for (unit_secs, suffix) in AGE_UNITS {
        if secs >= unit_secs {
            return format!("{}{} ago", secs / unit_secs, suffix);
        }
    }
    JUST_NOW.to_owned()
}

fn collapse_home(path: &str) -> String {
    match paths::home() {
        Some(home) => collapse_home_with(path, &home.to_string_lossy()),
        None => path.to_owned(),
    }
}

fn collapse_home_with(path: &str, home: &str) -> String {
    path.strip_prefix(home)
        .map(|rest| format!("~{rest}"))
        .unwrap_or_else(|| path.to_owned())
}

fn truncate_end(s: &str, max: usize) -> Cow<'_, str> {
    if s.width() <= max {
        return Cow::Borrowed(s);
    }
    let budget = max.saturating_sub(ELLIPSIS.width());
    let mut used = 0;
    let end = s
        .char_indices()
        .find_map(|(i, c)| {
            used += c.width().unwrap_or(0);
            (used > budget).then_some(i)
        })
        .unwrap_or(s.len());
    Cow::Owned(format!("{}{ELLIPSIS}", &s[..end]))
}

/// Keeps the tail, which is the part of a path that identifies the checkout.
fn truncate_start(s: &str, max: usize) -> Cow<'_, str> {
    if s.width() <= max {
        return Cow::Borrowed(s);
    }
    let budget = max.saturating_sub(ELLIPSIS.width());
    let mut used = 0;
    let start = s
        .char_indices()
        .rev()
        .find_map(|(i, c)| {
            used += c.width().unwrap_or(0);
            (used > budget).then_some(i + c.len_utf8())
        })
        .unwrap_or(0);
    Cow::Owned(format!("{ELLIPSIS}{}", &s[start..]))
}

/// Largest width that fits `allowed` without dropping below `floor`, unless
/// the natural width is already smaller than the floor.
fn fit(natural: usize, allowed: usize, floor: usize) -> usize {
    natural.min(allowed).max(natural.min(floor))
}

fn render_table(summaries: &[SessionSummary], now: u64, budget: Option<usize>) -> String {
    let rows: Vec<[String; 4]> = summaries.iter().map(|s| row_cells(s, now)).collect();
    let mut widths = HEADERS.map(UnicodeWidthStr::width);
    for row in &rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.width());
        }
    }
    let gaps = COLUMN_GAP.len() * (HEADERS.len() - 1);
    if let Some(budget) = budget {
        let rest = budget.saturating_sub(widths[0] + widths[3] + gaps);
        let project = rest.saturating_sub(MIN_TITLE_WIDTH);
        widths[2] = fit(widths[2], project, MIN_PROJECT_WIDTH);
        let title = rest.saturating_sub(widths[2]);
        widths[1] = fit(widths[1], title, MIN_TITLE_WIDTH);
    }

    let total: usize = widths.iter().sum::<usize>() + gaps;
    let mut out = String::new();
    let _ = writeln!(out, "{}", format_row(HEADERS, &widths));
    let _ = writeln!(out, "{}", RULE.to_string().repeat(total));
    for row in &rows {
        let cells = std::array::from_fn(|i| row[i].as_str());
        let _ = writeln!(out, "{}", format_row(cells, &widths));
    }
    out
}

fn row_cells(s: &SessionSummary, now: u64) -> [String; 4] {
    [
        s.id.to_string(),
        s.title.clone(),
        collapse_home(&s.cwd),
        age(s.updated_at, now),
    ]
}

fn format_row(cells: [&str; 4], widths: &[usize; 4]) -> String {
    let mut line = String::new();
    let last = cells.len() - 1;
    for (i, (cell, w)) in cells.iter().zip(widths).enumerate() {
        if i > 0 {
            line.push_str(COLUMN_GAP);
        }
        let cell = if i == PROJECT_COLUMN {
            truncate_start(cell, *w)
        } else {
            truncate_end(cell, *w)
        };
        line.push_str(&cell);
        if i < last {
            for _ in cell.width()..*w {
                line.push(' ');
            }
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use maki_agent::agent::NEWER_FORMAT;
    use maki_agent::session::NOTHING_TO_STORE;
    use maki_providers::Message;
    use serde_json::{Value, json};
    use tempfile::{TempDir, tempdir};

    use super::*;
    use test_case::test_case;

    const ORIGIN_CWD: &str = "/origin";
    const IMPORT_CWD: &str = "/imported";
    const MODEL: &str = "anthropic/claude-opus-5";
    const PROMPT: &str = "fix the bug";
    const TITLE: &str = "waiting on a permission";
    const NEEDS_INPUT_FIELD: &str = "needs_input";
    const TITLE_FIELD: &str = "title";
    const NEWER_FORMAT_VERSION: u32 = u32::MAX;
    const NOT_JSON: &str = "{ not json";
    const TABLE_NOW: u64 = 1_000_000;
    const TABLE_BUDGET: usize = 80;
    const LONG_TITLE: &str =
        "rework the session table so that a long title is cut off before the project column";
    const TABLE_IDS: [&str; 3] = [
        "01965087-4c71-7f00-8000-000000000001",
        "01965087-4c71-7f00-8000-000000000002",
        "01965087-4c71-7f00-8000-000000000003",
    ];

    fn storage() -> (TempDir, StateDir) {
        let dir = tempdir().expect("tempdir");
        let storage = StateDir::from_path(dir.path().join("state"));
        (dir, storage)
    }

    fn seed(storage: &StateDir, messages: Vec<Message>) -> MakiId {
        let mut session = AppSession::new(MODEL, ORIGIN_CWD);
        session.replace_messages(messages);
        store_new(session, storage).unwrap()
    }

    fn document(overrides: Value) -> String {
        let mut document = json!({
            "messages": [{ "role": "user", "content": [{ "type": "text", "text": PROMPT }] }]
        });
        document
            .as_object_mut()
            .unwrap()
            .extend(overrides.as_object().unwrap().clone());
        document.to_string()
    }

    fn import_text(text: &str, storage: &StateDir) -> Result<MakiId> {
        import_from(text.as_bytes(), IMPORT_CWD, storage)
    }

    fn error_chain(error: &Report) -> String {
        error
            .chain()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(": ")
    }

    #[test]
    fn export_then_import_round_trips_into_a_new_session_in_the_import_cwd() {
        let (_dir, storage) = storage();
        let origin = seed(&storage, vec![Message::user(PROMPT.into())]);

        let (json, live) = export_json(origin, &storage).unwrap();
        let imported = import_text(&json, &storage).unwrap();

        assert!(!live);
        assert_ne!(imported, origin);
        let copy = AppSession::load(imported, &storage).unwrap();
        assert_eq!(copy.cwd, IMPORT_CWD);
        assert_eq!(copy.messages(), [Message::user(PROMPT.into())]);
        assert_eq!(copy.model, MODEL);
        assert_eq!(AppSession::load(origin, &storage).unwrap().cwd, ORIGIN_CWD);
    }

    #[test]
    fn export_of_a_held_session_reads_it_as_flushed_and_says_so() {
        let (_dir, storage) = storage();
        let id = seed(&storage, vec![Message::user(PROMPT.into())]);
        let _holder = SessionClaim::acquire(id, &storage).unwrap();

        let (json, live) = export_json(id, &storage).unwrap();

        assert!(live);
        assert!(json.contains(PROMPT));
    }

    #[test]
    fn export_of_a_missing_session_reports_not_found() {
        let (_dir, storage) = storage();

        let error = export_json(MakiId::generate(), &storage).unwrap_err();

        assert!(error.to_string().contains(NOT_FOUND), "{error}");
    }

    #[test_case(NOT_JSON, None ; "malformed json")]
    #[test_case(&document(json!({ "thinking": "sideways" })), None ; "unparsable thinking")]
    #[test_case(&document(json!({ "format": NEWER_FORMAT_VERSION })), Some(NEWER_FORMAT) ; "newer format")]
    fn invalid_transcript_stores_nothing_and_names_the_problem(text: &str, cause: Option<&str>) {
        let (_dir, storage) = storage();

        let error = import_text(text, &storage).unwrap_err();

        assert_eq!(error.to_string(), INVALID_TRANSCRIPT);
        assert!(error.chain().count() > 1);
        if let Some(cause) = cause {
            assert!(error_chain(&error).contains(cause), "{error:?}");
        }
        assert!(AppSession::list_all(&storage).unwrap().is_empty());
    }

    #[test_case(r#"{"messages":[]}"# ; "empty messages")]
    #[test_case("{}" ; "no messages key at all")]
    #[test_case(r#"{"messages":[{"role":"user","content":[]}]}"# ; "empty after repair")]
    #[test_case(r#"{"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"done"}]}]}"# ; "only an orphan tool result")]
    fn empty_transcript_is_refused(text: &str) {
        let (_dir, storage) = storage();

        let error = import_text(text, &storage).unwrap_err();

        assert!(error_chain(&error).contains(NOTHING_TO_STORE), "{error:?}");
        assert!(AppSession::list_all(&storage).unwrap().is_empty());
    }

    fn summary(title: &str, cwd: &str, updated_at: u64) -> SessionSummary {
        SessionSummary {
            id: MakiId::generate(),
            title: title.to_owned(),
            cwd: cwd.to_owned(),
            updated_at,
        }
    }

    #[test_case(0, JUST_NOW)]
    #[test_case(59, JUST_NOW)]
    #[test_case(60, "1m ago")]
    #[test_case(3_599, "59m ago")]
    #[test_case(3_600, "1h ago")]
    #[test_case(86_399, "23h ago")]
    #[test_case(86_400, "1d ago")]
    #[test_case(604_800, "1w ago")]
    #[test_case(2_592_000, "1mo ago")]
    #[test_case(31_536_000, "1y ago")]
    fn age_formats_elapsed(secs: u64, expected: &str) {
        assert_eq!(age(0, secs), expected);
    }

    #[test_case("/home/tony/c/maki", "/home/tony", "~/c/maki" ; "under_home")]
    #[test_case("/workspace/maki", "/home/tony", "/workspace/maki" ; "outside_home")]
    #[test_case("/home/tony", "/home/tony", "~" ; "home_itself")]
    fn collapse_home_rewrites_prefix(cwd: &str, home: &str, expected: &str) {
        assert_eq!(collapse_home_with(cwd, home), expected);
    }

    #[test_case("short", 10, "short" ; "fits_untouched")]
    #[test_case("exact", 5, "exact" ; "exact_fit")]
    #[test_case("longer", 5, "long…" ; "ascii")]
    #[test_case("文档文档", 5, "文档…" ; "cjk_stops_before_overflow")]
    #[test_case("🚀🚀🚀", 4, "🚀…" ; "emoji")]
    fn truncate_end_caps_at_width(input: &str, max: usize, expected: &str) {
        assert_eq!(truncate_end(input, max), expected);
        assert!(truncate_end(input, max).width() <= max);
    }

    #[test_case("~/c/maki", 10, "~/c/maki" ; "fits_untouched")]
    #[test_case("~/c/maki", 5, "…maki" ; "ascii_tail")]
    #[test_case("~/文档/proj", 6, "…/proj" ; "cjk_path")]
    fn truncate_start_keeps_tail(input: &str, max: usize, expected: &str) {
        assert_eq!(truncate_start(input, max), expected);
        assert!(truncate_start(input, max).width() <= max);
    }

    #[test_case(None, "unbounded" ; "unbounded")]
    #[test_case(Some(TABLE_BUDGET), "fitted" ; "fitted")]
    fn session_table(budget: Option<usize>, snapshot: &str) {
        let rows = [
            ("fix the bug", "/workspace/maki", TABLE_NOW),
            (LONG_TITLE, "/workspace/a/deeply/nested/project/checkout", 0),
            ("文档 review 🚀", "/workspace/文档", TABLE_NOW - 86_400),
        ];
        let summaries: Vec<SessionSummary> = rows
            .into_iter()
            .zip(TABLE_IDS)
            .map(|((title, cwd, updated_at), id)| SessionSummary {
                id: id.parse().unwrap(),
                title: title.to_owned(),
                cwd: cwd.to_owned(),
                updated_at,
            })
            .collect();
        insta::assert_snapshot!(snapshot, render_table(&summaries, TABLE_NOW, budget));
    }

    #[test_case(LiveState::Running, true, NEEDS_INPUT_MARK ; "needs_input_wins")]
    #[test_case(LiveState::Running, false, RUNNING_MARK ; "running")]
    #[test_case(LiveState::Unreachable, false, UNREACHABLE_MARK ; "dead_worker")]
    fn a_live_session_is_marked(state: LiveState, needs_input: bool, expected: &str) {
        let stored = summary(TITLE, ORIGIN_CWD, 0);
        let id = stored.id;
        let live = LiveSessions::from([(id, Live { state, needs_input })]);
        let quiet = summary(TITLE, ORIGIN_CWD, 0);

        let marked = marked(vec![stored, quiet], &live);

        assert_eq!(marked[0].title, format!("{expected} {TITLE}"));
        assert_eq!(marked[1].title, TITLE);
    }

    #[test]
    fn json_lists_needs_input_of_a_live_session() {
        let stored = summary(TITLE, ORIGIN_CWD, 0);
        let live = Live {
            state: LiveState::RequiresAction,
            needs_input: true,
        };
        let listed = Listed {
            summary: &stored,
            live: Some(&live),
        };

        let json = serde_json::to_value(&listed).unwrap();

        assert_eq!(json[NEEDS_INPUT_FIELD], true);
        assert_eq!(json[TITLE_FIELD], TITLE);
    }

    #[test]
    fn render_table_fits_budget_with_wide_chars() {
        let table = render_table(
            &[summary(&"文".repeat(40), "/workspace/文档", 0)],
            100,
            Some(80),
        );
        for line in table.lines() {
            assert!(line.width() <= 80);
        }
    }
}
