use std::borrow::Cow;
use std::env;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use color_eyre::Result;
use color_eyre::eyre::{Context, Report, bail, eyre};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use maki_agent::agent::SessionExport;
use maki_agent::session::{StoredSession, store_new};
use maki_agent::{AtifExport, AtifMedia, AtifOptions, SubagentMode, Transcript, to_atif};
use maki_storage::id::MakiId;
use maki_storage::paths;
use maki_storage::sessions::{SessionClaim, SessionSummary};
use maki_storage::{StateDir, now_epoch};
use maki_ui::AppSession;

use crate::cli::SessionExportFormat;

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
const OUTPUT_REQUIRED: &str = "--output is required for --atif-subagents split and --extract-media";
const OUTPUT_NOT_A_DIRECTORY: &str =
    "--output must be a directory for --atif-subagents split and --extract-media";
const NOTHING_TO_EXPORT: &str = "nothing to export";

pub fn list(global: bool, json: bool, storage: &StateDir) -> Result<()> {
    let summaries = if global {
        AppSession::list_all(storage)
    } else {
        let cwd = env::current_dir().context("read current directory")?;
        AppSession::list(&cwd.to_string_lossy(), storage)
    }
    .context("list sessions")?;

    if json {
        println!(
            "{}",
            serde_json::to_string(&summaries).context("serialize session summaries")?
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
    let table = render_table(&summaries, now_epoch(), terminal_budget());
    print!("{table}");
    Ok(())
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

pub fn export(
    session_id: &str,
    storage: &StateDir,
    format: SessionExportFormat,
    output: Option<&Path>,
    atif: &AtifOptions,
) -> Result<()> {
    let id = parse_id(session_id)?;
    match format {
        SessionExportFormat::Json => {
            let (json, live) = export_json(id, storage)?;
            if live {
                eprintln!("{LIVE_SESSION_NOTICE}");
            }
            writeln!(io::stdout().lock(), "{json}").context("write transcript")
        }
        SessionExportFormat::Atif => export_atif(id, storage, output, atif),
    }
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

fn parse_id(session_id: &str) -> Result<MakiId> {
    session_id
        .parse()
        .map_err(|e| eyre!("invalid session id {session_id:?}: {e}"))
}

/// Reads without a claim, so it also works for a session a running maki
/// holds, and without resolving the model, so it works for one this machine
/// cannot run.
fn read_session(id: MakiId, storage: &StateDir) -> Result<StoredSession> {
    AppSession::read_only(id, storage).map_err(|e| {
        if e.is_not_found() {
            eyre!("session {id} {NOT_FOUND}")
        } else {
            Report::new(e).wrap_err("read session")
        }
    })
}

/// The flag says whether the session is held right now, which the caller
/// reports.
fn export_json(id: MakiId, storage: &StateDir) -> Result<(String, bool)> {
    let session = read_session(id, storage)?;
    let live = SessionClaim::is_held(id, storage);
    let json =
        serde_json::to_string(&SessionExport::stored(session)).context("serialize transcript")?;
    Ok((json, live))
}

fn export_atif(
    id: MakiId,
    storage: &StateDir,
    output: Option<&Path>,
    options: &AtifOptions,
) -> Result<()> {
    let session = read_session(id, storage)?;
    if SessionClaim::is_held(id, storage) {
        eprintln!("{LIVE_SESSION_NOTICE}");
    }
    let export = to_atif(&session, options);
    write_atif(&export, output, options, io::stdout().lock())
}

fn write_atif(
    export: &AtifExport,
    output: Option<&Path>,
    options: &AtifOptions,
    mut stdout: impl Write,
) -> Result<()> {
    let directory = options.subagents == SubagentMode::Split
        || options.extract_media
        || export.documents.len() > 1;
    match output {
        Some(path) if directory => write_atif_directory(export, path),
        Some(path) => write_atif_file(export, path),
        None if directory => bail!("{OUTPUT_REQUIRED}"),
        None => {
            for (_, body) in &export.documents {
                stdout
                    .write_all(body.as_bytes())
                    .context("write ATIF document")?;
            }
            Ok(())
        }
    }
}

fn write_atif_directory(export: &AtifExport, directory: &Path) -> Result<()> {
    if directory.exists() && !directory.is_dir() {
        bail!("{OUTPUT_NOT_A_DIRECTORY}: {}", directory.display());
    }
    fs::create_dir_all(directory)
        .with_context(|| format!("create output directory {}", directory.display()))?;
    for (name, body) in &export.documents {
        let path = directory.join(name);
        fs::write(&path, body).with_context(|| format!("write {}", path.display()))?;
    }
    write_media(&export.media, directory)
}

fn write_atif_file(export: &AtifExport, path: &Path) -> Result<()> {
    let Some((_, body)) = export.documents.first() else {
        bail!("{NOTHING_TO_EXPORT}");
    };
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    if let Some(directory) = directory {
        fs::create_dir_all(directory).with_context(|| format!("create {}", directory.display()))?;
    }
    fs::write(path, body).with_context(|| format!("write {}", path.display()))?;
    write_media(&export.media, directory.unwrap_or(Path::new(".")))
}

fn write_media(media: &[AtifMedia], directory: &Path) -> Result<()> {
    for item in media {
        let path = directory.join(&item.path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let bytes = BASE64
            .decode(&item.data)
            .with_context(|| format!("decode media {}", item.path))?;
        fs::write(&path, bytes).with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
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
    use std::sync::Arc;

    use maki_agent::agent::NEWER_FORMAT;
    use maki_agent::atif::ATIF_VERSION;
    use maki_agent::session::NOTHING_TO_STORE;
    use maki_providers::{ContentBlock, ImageMediaType, ImageSource, Message, Role};
    use serde_json::{Value, json};
    use tempfile::{TempDir, tempdir};

    use super::*;
    use test_case::test_case;

    const ORIGIN_CWD: &str = "/origin";
    const IMPORT_CWD: &str = "/imported";
    const MODEL: &str = "anthropic/claude-opus-5";
    const PROMPT: &str = "fix the bug";
    const NEWER_FORMAT_VERSION: u32 = u32::MAX;
    const NOT_JSON: &str = "{ not json";
    const TABLE_NOW: u64 = 1_000_000;
    const TABLE_BUDGET: usize = 80;
    const TASK_ID: &str = "task-1";
    const SUB_PROMPT: &str = "find the config";
    const IMAGE_DATA: &str = "aGk=";
    const IMAGE_BYTES: &[u8] = b"hi";
    const ROOT_DOCUMENT: &str = "trajectory.atif.jsonl";
    const SPLIT_DOCUMENT: &str = "trajectory.atif.task-1.jsonl";
    const SUBAGENT_LINEAGE: &str = "\"parent_reason\":\"subagent\"";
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

    fn seed_with_subagent(storage: &StateDir) -> MakiId {
        let mut session = AppSession::new(MODEL, ORIGIN_CWD);
        session.replace_messages(vec![
            Message::user(PROMPT.into()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(
                    TASK_ID,
                    "task",
                    json!({ "prompt": SUB_PROMPT }),
                )],
                ..Message::default()
            },
        ]);
        session.set_subagent_messages(
            TASK_ID.into(),
            vec![Message::user(SUB_PROMPT.into())],
            |_: &Message| Vec::new(),
        );
        store_new(session, storage).unwrap()
    }

    fn seed_with_image(storage: &StateDir) -> MakiId {
        seed(
            storage,
            vec![Message::user_with_images(
                "look at this".into(),
                vec![ImageSource::new(ImageMediaType::Png, Arc::from(IMAGE_DATA))],
            )],
        )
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

    #[test]
    fn atif_export_writes_ndjson_to_stdout() {
        let (_dir, storage) = storage();
        let id = seed(&storage, vec![Message::user(PROMPT.into())]);
        let export = to_atif(
            &read_session(id, &storage).unwrap(),
            &AtifOptions::default(),
        );
        let mut stdout = Vec::new();

        write_atif(&export, None, &AtifOptions::default(), &mut stdout).unwrap();

        let body = String::from_utf8(stdout).unwrap();
        let first: Value = serde_json::from_str(body.lines().next().unwrap()).unwrap();
        assert_eq!(first["type"], "meta");
        assert_eq!(first["meta"]["schema_version"], ATIF_VERSION);
        assert!(body.contains(&format!("\"trajectory_id\":\"{id}\"")));
    }

    #[test]
    fn atif_export_writes_one_document_to_a_file() {
        let (_dir, storage) = storage();
        let id = seed(&storage, vec![Message::user(PROMPT.into())]);
        let options = AtifOptions::default();
        let export = to_atif(&read_session(id, &storage).unwrap(), &options);
        let output = tempdir().unwrap();
        let path = output.path().join(ROOT_DOCUMENT);

        write_atif(&export, Some(&path), &options, &mut Vec::new()).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), export.documents[0].1);
    }

    #[test]
    fn split_subagents_write_one_document_per_file() {
        let (_dir, storage) = storage();
        let id = seed_with_subagent(&storage);
        let options = AtifOptions {
            subagents: SubagentMode::Split,
            ..AtifOptions::default()
        };
        let export = to_atif(&read_session(id, &storage).unwrap(), &options);
        let output = tempdir().unwrap();

        write_atif(&export, Some(output.path()), &options, &mut Vec::new()).unwrap();

        let root = fs::read_to_string(output.path().join(ROOT_DOCUMENT)).unwrap();
        let split = fs::read_to_string(output.path().join(SPLIT_DOCUMENT)).unwrap();
        assert!(root.contains(&format!("\"trajectory_id\":\"{id}\"")));
        assert!(!root.contains(SUBAGENT_LINEAGE));
        assert!(split.contains(SUBAGENT_LINEAGE));
        assert!(split.contains(&format!("\"trajectory_id\":\"{TASK_ID}\"")));
    }

    #[test]
    fn extracted_media_files_match_the_document_uris() {
        let (_dir, storage) = storage();
        let id = seed_with_image(&storage);
        let options = AtifOptions {
            extract_media: true,
            ..AtifOptions::default()
        };
        let export = to_atif(&read_session(id, &storage).unwrap(), &options);
        let output = tempdir().unwrap();

        write_atif(&export, Some(output.path()), &options, &mut Vec::new()).unwrap();

        assert_eq!(export.media.len(), 1);
        let media = &export.media[0];
        let document = fs::read_to_string(output.path().join(ROOT_DOCUMENT)).unwrap();
        assert!(document.contains(&format!("\"uri\":\"{}\"", media.path)));
        assert_eq!(
            fs::read(output.path().join(&media.path)).unwrap(),
            IMAGE_BYTES
        );
    }

    #[test]
    fn directory_export_without_output_is_refused() {
        let options = AtifOptions {
            extract_media: true,
            ..AtifOptions::default()
        };

        let error =
            write_atif(&AtifExport::default(), None, &options, &mut Vec::new()).unwrap_err();

        assert!(error.to_string().contains(OUTPUT_REQUIRED), "{error}");
    }

    #[test]
    fn directory_export_refuses_a_file_output() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("export.jsonl");
        fs::write(&file, "").unwrap();
        let options = AtifOptions {
            subagents: SubagentMode::Split,
            ..AtifOptions::default()
        };

        let error = write_atif(
            &AtifExport::default(),
            Some(&file),
            &options,
            &mut Vec::new(),
        )
        .unwrap_err();

        assert!(
            error.to_string().contains(OUTPUT_NOT_A_DIRECTORY),
            "{error}"
        );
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
