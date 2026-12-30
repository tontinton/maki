//! What every golden shares: a sandbox the binary cannot see past, a peer that
//! drives it over stdio, and the redactions that make two runs read the same.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::mem;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::sync::LazyLock;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use regex::Regex;
#[cfg(unix)]
use rustix::process::{Pid, Signal, kill_process};
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::scripted_provider::ScriptedProvider;

pub const MODEL: &str = "anthropic/claude-sonnet-4-5";
pub const WRITE_TOOL: &str = "write";
pub const BASH_TOOL: &str = "bash";
/// What stderr says once nobody reads stdout.
pub const UNWRITTEN: &str = "cannot write to stdout";

/// Only a guard against a hung binary: every wait ends on a protocol message.
pub const HANG_GUARD: Duration = Duration::from_secs(120);
pub const BINARY: &str = env!("CARGO_BIN_EXE_maki");
const VERSION: &str = env!("CARGO_PKG_VERSION");

pub const PATH_VAR: &str = "PATH";
pub const HOME_VAR: &str = "HOME";
const API_KEY_VAR: &str = "ANTHROPIC_API_KEY";
const API_KEY: &str = "sk-ant-api03-golden";
/// Every provider that could answer on loopback without a key is pointed at
/// the script too, so a local Ollama on the machine running the tests cannot
/// leak into a model list.
const PROVIDER_HOST_VARS: [&str; 3] = ["ANTHROPIC_BASE_URL", "OLLAMA_HOST", "LLAMA_CPP_HOST"];
const ALL_PROXY_VAR: &str = "all_proxy";
const NO_PROXY_VAR: &str = "no_proxy";
/// Nothing listens on the discard port, so a request for anything but the
/// script fails at once instead of reaching the network.
const DEAD_PROXY: &str = "http://127.0.0.1:9";
const LOOPBACK_HOSTS: &str = "127.0.0.1,localhost";

const HOME_DIR: &str = "home";
const WORK_DIR: &str = "work";
/// Marks the working dir as a checkout root, which is where every upward
/// walk (instructions, project config, trust) stops. Without it, a temp root
/// inside some repository would load that repository's `AGENTS.md`.
const CHECKOUT_MARKER: &str = ".git";
/// The same boundary for any `git` the binary runs: the marker is no real
/// repository, so git would otherwise keep looking above it.
const GIT_CEILING_VAR: &str = "GIT_CEILING_DIRECTORIES";
const CONFIG_HOME: &str = ".config";
const STATE_HOME: &str = ".local/state";
const DATA_HOME: &str = ".local/share";
const CACHE_HOME: &str = ".cache";
const XDG_DIRS: [(&str, &str); 4] = [
    ("XDG_CONFIG_HOME", CONFIG_HOME),
    ("XDG_STATE_HOME", STATE_HOME),
    ("XDG_DATA_HOME", DATA_HOME),
    ("XDG_CACHE_HOME", CACHE_HOME),
];
const APP_DIR: &str = "maki";
const SESSIONS_DIR: &str = "sessions";
const SESSION_EXTENSION: &str = "jsonl";
/// A fresh, empty models.dev cache, so no run downloads the catalog.
const CATALOG_CACHE_FILE: &str = "models-dev-catalog.json";
const EMPTY_CATALOG: &str = "{}";

/// Wall clock, elapsed time, and the hash of a prompt that states the date.
const VOLATILE_KEYS: [&str; 6] = [
    "created_at",
    "updated_at",
    "duration_ms",
    "duration_api_ms",
    "date",
    "fingerprint",
];
const SESSION_ID_PLACEHOLDER: &str = "[SESSION_ID]";
const SESSION_ID_FIELD: &str = "session_id";
/// Numbered by first appearance, so a golden still shows which messages
/// share an id.
const MESSAGE_ID_PLACEHOLDER: &str = "MESSAGE_ID";
const MESSAGE_ID_FIELDS: [&str; 2] = ["message_id", "messageId"];
const CWD_PLACEHOLDER: &str = "[CWD]";
const HOME_PLACEHOLDER: &str = "[HOME]";
const ROOT_PLACEHOLDER: &str = "[ROOT]";
const PROVIDER_PLACEHOLDER: &str = "[PROVIDER]";
const VERSION_PLACEHOLDER: &str = "[VERSION]";
const PLATFORM_PLACEHOLDER: &str = "Platform: [PLATFORM]";
const UUID_PLACEHOLDER: &str = "[UUID]";
const DATE_PLACEHOLDER: &str = "[DATE]";
const PROJECT_ID_PLACEHOLDER: &str = "[PROJECT_ID]";
const RECORD_TAG: &str = "t";
const HEADER_RECORD: &str = "header";
const FRAME_RECORD: &str = "frame";
const META_RECORD: &str = "meta";
const MESSAGE_RECORD: &str = "msg";
const SUBAGENT_MESSAGE_RECORD: &str = "sub_msg";
const TOOL_OUTPUT_RECORD: &str = "out";
const TOOL_OUTPUT_ID: &str = "id";

const SYSTEM_FIELD: &str = "system";
const TOOLS_FIELD: &str = "tools";
const MESSAGES_FIELD: &str = "messages";
/// Breakpoints follow the end of the conversation, so they move between two
/// requests that only appended.
const CACHE_CONTROL_FIELD: &str = "cache_control";
const UNCHANGED: &str = "[same as the previous request]";
const TOOL_NAME_FIELD: &str = "name";
const TOOL_NAMES_FIELD: &str = "names";
const TOOL_SCHEMAS_FIELD: &str = "schemas";
const SESSION_SYSTEM: &str = "/frame/d/system";
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

const META_CONTEXT_SIZE_FIELD: &str = "context_size";
const META_TOKEN_USAGE_FIELD: &str = "token_usage";
const META_USAGE_BY_SPEC_FIELD: &str = "usage_by_spec";
const ESTIMATED_CONTEXT_SIZE: &str = "[estimated]";

const SENT: &str = ">>";
const RECEIVED: &str = "<<";
const NO_SESSION: &str = "<none>";

const SANDBOX_FAILED: &str = "cannot build the golden sandbox";
const SPAWN_FAILED: &str = "cannot spawn maki";
const STDIN_CLOSED: &str = "maki closed its stdin";
const NEVER_ARRIVED: &str = "maki never sent";
const NEVER_EXITED: &str = "maki never closed its stdout";
const MANY_SESSIONS: &str = "a golden run wrote more than one session";
const NOT_SAVED: &str = "the process left without its session on disk";
const SESSION_UNREADABLE: &str = "cannot read the session file";
const SYSTEM_EDITED: &str = "the system prompt changed mid-session";
const TOOLS_EDITED: &str = "tools were edited mid-session, not appended";
const MESSAGES_EDITED: &str = "earlier messages were edited mid-session";
const NO_CONTEXT_ESTIMATE: &str = "an unmeasured session saved no context size estimate";

static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap()
});
/// Today's date, as the prompt states it wherever it lands in text.
static DATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b\d{4}-\d{2}-\d{2}\b").unwrap());
/// Per-project state dirs are named after the working dir plus a hash of
/// its path, which is a fresh temp dir on every run.
static PROJECT_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!(r"\b{WORK_DIR}-[0-9a-f]{{16}}\b")).unwrap());
/// The OS the prompt's environment section names.
static PLATFORM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bPlatform: \w+").unwrap());

/// How a golden shows the system prompt and the tool schemas. Only one golden
/// shows them whole. The rest show a digest and the tool names, so rewording a
/// prompt changes a line in each of them, not hundreds, and still fails them.
pub enum Schemas {
    Full,
    Digest,
}

impl Schemas {
    /// Takes a redacted request, so the digest does not see temp paths or the date.
    fn request(&self, mut request: Value) -> Value {
        if let Self::Digest = self {
            if let Some(system) = request.get_mut(SYSTEM_FIELD) {
                *system = json!(digest(system));
            }
            if let Some(tools) = request.get_mut(TOOLS_FIELD) {
                let names: Vec<Value> = tools
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|tool| tool[TOOL_NAME_FIELD].clone())
                    .collect();
                *tools = json!({TOOL_NAMES_FIELD: names, TOOL_SCHEMAS_FIELD: digest(tools)});
            }
        }
        request
    }

    fn session(&self, mut session: Value) -> Value {
        if let (Self::Digest, Some(system)) = (self, session.pointer_mut(SESSION_SYSTEM)) {
            *system = json!(digest(system));
        }
        session
    }
}

/// FNV-1a, which needs no dependency and reads the same on every platform.
fn digest(value: &Value) -> String {
    let hash = value.to_string().bytes().fold(FNV_OFFSET, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
    });
    format!("[digest {hash:016x}]")
}

/// A home, XDG dirs and a working dir of the run's own, under one temp root.
/// `cwd` and `home` are siblings, so a file in `home` is outside the project.
pub struct Sandbox {
    _root: TempDir,
    root: PathBuf,
    home: PathBuf,
    cwd: PathBuf,
}

impl Sandbox {
    pub fn new() -> Self {
        let dir = TempDir::new().expect(SANDBOX_FAILED);
        let root = dir.path().canonicalize().expect(SANDBOX_FAILED);
        let home = root.join(HOME_DIR);
        let cwd = root.join(WORK_DIR);
        let cache = home.join(CACHE_HOME).join(APP_DIR);
        for path in [&cwd.join(CHECKOUT_MARKER), &cache] {
            fs::create_dir_all(path).expect(SANDBOX_FAILED);
        }
        fs::write(cache.join(CATALOG_CACHE_FILE), EMPTY_CATALOG).expect(SANDBOX_FAILED);
        Self {
            _root: dir,
            root,
            home,
            cwd,
        }
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    /// The binary with nothing of this machine's environment but `PATH`.
    pub fn command(&self, provider: &ScriptedProvider) -> Command {
        let mut command = Command::new(BINARY);
        command
            .current_dir(&self.cwd)
            .env_clear()
            .env(HOME_VAR, &self.home)
            .envs(XDG_DIRS.map(|(var, dir)| (var, self.home.join(dir))))
            .envs(provider_env(provider))
            .env(GIT_CEILING_VAR, &self.root);
        if let Some(path) = env::var_os(PATH_VAR) {
            command.env(PATH_VAR, path);
        }
        command
    }

    /// The whole observable outcome of a finished run, redacted. The first
    /// provider request is shown whole, later ones without the prefix they
    /// are proven to share with it.
    pub fn golden(&self, provider: &ScriptedProvider, run: Run, schemas: Schemas) -> String {
        let session = self.session();
        // `cwd` and `home` sit inside `root`, so they go first.
        let mut replacements = vec![
            (display(&self.cwd), CWD_PLACEHOLDER.to_owned()),
            (display(&self.home), HOME_PLACEHOLDER.to_owned()),
            (display(&self.root), ROOT_PLACEHOLDER.to_owned()),
            (
                provider.origin().to_owned(),
                PROVIDER_PLACEHOLDER.to_owned(),
            ),
        ];
        // Before the session id, which a stored message's id may hold.
        let shown = run.transcript.iter().filter_map(Line::value);
        let records = session.iter().map(|(_, records)| records);
        replacements.extend(message_id_placeholders(shown.chain(records)));
        // A run that failed before any answer leaves no file, so its id is
        // only in what the run printed.
        let id = session
            .as_ref()
            .map(|(id, _)| id.clone())
            .or_else(|| run.reported_session_id());
        if let Some(id) = id {
            replacements.push((id, SESSION_ID_PLACEHOLDER.to_owned()));
        }
        let redactor = Redactor { replacements };
        let requests = provider.requests();
        assert_append_only(&requests);
        let requests: Vec<Value> = requests
            .iter()
            .map(|request| schemas.request(redactor.value(request)))
            .collect();
        let requests: Vec<String> = without_shared_prefix(&requests)
            .iter()
            .enumerate()
            .map(|(index, request)| format!("#{} {}", index + 1, pretty(request)))
            .collect();
        let transcript: Vec<String> = run
            .transcript
            .iter()
            .map(|line| redactor.line(line))
            .collect();
        let session = session.map_or_else(
            || NO_SESSION.to_owned(),
            |(_, records)| pretty(&schemas.session(redactor.value(&records))),
        );
        format!(
            "exit code: {:?}\n\n--- transcript ---\n{}\n\n--- stderr ---\n{}\n--- provider requests ---\n{}\n\n--- session ---\n{session}\n",
            run.exit_code,
            transcript.join("\n"),
            redactor.text(&run.stderr),
            requests.join("\n"),
        )
    }

    /// Whether a session file holds `text`.
    #[cfg(target_os = "linux")]
    pub fn has_saved(&self, text: &str) -> bool {
        let logs = self.sessions().into_iter();
        logs.filter_map(|log| fs::read_to_string(log).ok())
            .any(|log| log.contains(text))
    }

    /// The session files, without one that is still being written for the first time.
    fn sessions(&self) -> Vec<PathBuf> {
        let dir = self.home.join(STATE_HOME).join(APP_DIR).join(SESSIONS_DIR);
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == SESSION_EXTENSION))
            .collect()
    }

    /// The run is over, and its session file holds each of `said`.
    pub fn assert_saved(&self, said: &[&str]) {
        let (_, records) = self.session().expect(NOT_SAVED);
        let records = records.to_string();
        for said in said {
            assert!(records.contains(said), "{NOT_SAVED}: {said}: {records}");
        }
    }

    /// The session log and its id, the file stem. At most one per run.
    pub fn session(&self) -> Option<(String, Value)> {
        let mut files = self.sessions();
        assert!(files.len() <= 1, "{MANY_SESSIONS}: {files:?}");
        let path = files.pop()?;
        let id = path.file_stem()?.to_str()?.to_owned();
        let log = fs::read_to_string(&path).expect(SESSION_UNREADABLE);
        Some((id, session_records(&log)))
    }
}

/// Runs with a stdout that nobody reads, and with `2>&1` no stderr either.
pub fn unread(mut command: Command, with_stderr: bool) -> Output {
    let (reader, writer) = io::pipe().expect(SPAWN_FAILED);
    drop(reader);
    if with_stderr {
        command.stderr(writer.try_clone().expect(SPAWN_FAILED));
    }
    command
        .stdin(Stdio::null())
        .stdout(writer)
        .output()
        .expect(SPAWN_FAILED)
}

/// Points every provider the binary could reach at the script.
pub fn provider_env(provider: &ScriptedProvider) -> Vec<(&'static str, &str)> {
    PROVIDER_HOST_VARS
        .map(|var| (var, provider.origin()))
        .into_iter()
        .chain([
            (API_KEY_VAR, API_KEY),
            (ALL_PROXY_VAR, DEAD_PROXY),
            (NO_PROXY_VAR, LOOPBACK_HOSTS),
        ])
        .collect()
}
fn display(path: &Path) -> String {
    path.display().to_string()
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap()
}

/// Checkpoint timing decides how many frame, meta and output records a run
/// writes. So, like a loader, only the last frame and meta count and outputs
/// are keyed by call id. The spend by model is a map, whose order means nothing.
fn session_records(log: &str) -> Value {
    let mut header = Value::Null;
    let mut frame = Value::Null;
    let mut meta = Value::Null;
    let mut messages = Vec::new();
    let mut subagent_messages = Vec::new();
    let mut tool_outputs = BTreeMap::new();
    let mut other = Vec::new();
    for line in log.lines().filter(|line| !line.is_empty()) {
        let record: Value = serde_json::from_str(line).expect(SESSION_UNREADABLE);
        let tag = record[RECORD_TAG].as_str().unwrap_or_default().to_owned();
        match tag.as_str() {
            HEADER_RECORD => header = record,
            FRAME_RECORD => frame = record,
            META_RECORD => meta = record,
            MESSAGE_RECORD => messages.push(record),
            SUBAGENT_MESSAGE_RECORD => subagent_messages.push(record),
            TOOL_OUTPUT_RECORD => {
                let id = record[TOOL_OUTPUT_ID]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                tool_outputs.insert(id, record);
            }
            _ => other.push(record),
        }
    }
    without_estimated_context(&mut meta);
    if let Some(usage) = meta
        .get_mut(META_USAGE_BY_SPEC_FIELD)
        .and_then(Value::as_object_mut)
    {
        usage.sort_keys();
    }
    json!({
        "header": header,
        "frame": frame,
        "messages": messages,
        "subagent_messages": subagent_messages,
        "tool_outputs": tool_outputs,
        "meta": meta,
        "other": other,
    })
}

/// A session the provider never reported usage for estimates its context size
/// from the length of its prompt, which holds the temp cwd, so the number
/// changes with `TMPDIR`. A measured size is kept, since it is the script's.
fn without_estimated_context(meta: &mut Value) {
    let measured = meta[META_TOKEN_USAGE_FIELD]
        .as_object()
        .is_some_and(|usage| usage.values().any(|count| count.as_u64() != Some(0)));
    let Some(size) = meta.get_mut(META_CONTEXT_SIZE_FIELD).filter(|_| !measured) else {
        return;
    };
    assert!(
        size.as_u64().is_some_and(|size| size > 0),
        "{NO_CONTEXT_ESTIMATE}"
    );
    *size = json!(ESTIMATED_CONTEXT_SIZE);
}

/// One scripted provider serves one session, and a session's requests only
/// grow at the end (the append-only invariant in AGENTS.md). Anything else
/// voids the prompt cache, so it fails here rather than in a snapshot diff.
pub fn assert_append_only(requests: &[Value]) {
    for (index, pair) in requests.windows(2).enumerate() {
        let [prev, next] = [&pair[0], &pair[1]].map(without_cache_control);
        let request = index + 2;
        assert_eq!(
            prev[SYSTEM_FIELD], next[SYSTEM_FIELD],
            "{SYSTEM_EDITED}: request {request}"
        );
        assert!(
            starts_with(&next[TOOLS_FIELD], &prev[TOOLS_FIELD]),
            "{TOOLS_EDITED}: request {request}"
        );
        assert!(
            starts_with(&next[MESSAGES_FIELD], &prev[MESSAGES_FIELD]),
            "{MESSAGES_EDITED}: request {request}"
        );
    }
}

fn starts_with(longer: &Value, prefix: &Value) -> bool {
    match (longer.as_array(), prefix.as_array()) {
        (Some(longer), Some(prefix)) => longer.starts_with(prefix),
        _ => longer == prefix,
    }
}

fn without_cache_control(value: &Value) -> Value {
    match value {
        Value::Array(items) => items.iter().map(without_cache_control).collect(),
        Value::Object(fields) => fields
            .iter()
            .filter(|(key, _)| *key != CACHE_CONTROL_FIELD)
            .map(|(key, field)| (key.clone(), without_cache_control(field)))
            .collect(),
        other => other.clone(),
    }
}

/// After the first request, a system prompt or tool list equal to the one
/// before becomes a marker, so each is printed once. Messages stay whole
/// because where the cache breakpoints sit is part of the wire.
fn without_shared_prefix(requests: &[Value]) -> Vec<Value> {
    let mut shown = requests.to_vec();
    for (request, previous) in shown.iter_mut().skip(1).zip(requests) {
        for field in [SYSTEM_FIELD, TOOLS_FIELD] {
            if request.get(field).is_some() && request.get(field) == previous.get(field) {
                request[field] = json!(UNCHANGED);
            }
        }
    }
    shown
}

/// Each distinct message id in `values` and its placeholder. A longer id
/// is replaced first, so one that starts another, like `s-1` and `s-10`,
/// leaves it whole.
fn message_id_placeholders<'a>(values: impl Iterator<Item = &'a Value>) -> Vec<(String, String)> {
    let mut ids = Vec::new();
    for value in values {
        collect_message_ids(value, &mut ids);
    }
    let mut placeholders: Vec<(String, String)> = ids
        .into_iter()
        .enumerate()
        .map(|(index, id)| (id, format!("[{MESSAGE_ID_PLACEHOLDER}_{}]", index + 1)))
        .collect();
    placeholders.sort_by_key(|(id, _)| Reverse(id.len()));
    placeholders
}

fn collect_message_ids(value: &Value, ids: &mut Vec<String>) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_message_ids(item, ids);
            }
        }
        Value::Object(fields) => {
            for (key, field) in fields {
                match field.as_str() {
                    Some(id) if MESSAGE_ID_FIELDS.contains(&key.as_str()) => {
                        if !ids.iter().any(|known| known == id) {
                            ids.push(id.to_owned());
                        }
                    }
                    _ => collect_message_ids(field, ids),
                }
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

struct Redactor {
    replacements: Vec<(String, String)>,
}

impl Redactor {
    fn line(&self, line: &Line) -> String {
        match line {
            Line::Sent(message) => format!("{SENT} {}", self.pretty(message)),
            Line::Received(message) => format!("{RECEIVED} {}", self.pretty(message)),
            Line::Raw(text) => format!("{RECEIVED} {}", self.text(text)),
        }
    }

    fn pretty(&self, value: &Value) -> String {
        serde_json::to_string_pretty(&self.value(value)).unwrap()
    }

    fn value(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => Value::String(self.text(text)),
            Value::Array(items) => items.iter().map(|item| self.value(item)).collect(),
            Value::Object(fields) => fields
                .iter()
                .map(|(key, field)| {
                    let field = if VOLATILE_KEYS.contains(&key.as_str()) {
                        json!(format!("[{key}]"))
                    } else {
                        self.value(field)
                    };
                    (self.text(key), field)
                })
                .collect(),
            Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        }
    }

    fn text(&self, text: &str) -> String {
        let replaced = self
            .replacements
            .iter()
            .fold(text.to_owned(), |text, (from, to)| text.replace(from, to));
        let replaced = UUID.replace_all(&replaced, UUID_PLACEHOLDER);
        let replaced = DATE.replace_all(&replaced, DATE_PLACEHOLDER);
        let replaced = PROJECT_ID.replace_all(&replaced, PROJECT_ID_PLACEHOLDER);
        let replaced = PLATFORM.replace_all(&replaced, PLATFORM_PLACEHOLDER);
        without_version(&replaced)
    }
}

/// The version wherever it stands on its own, as in `maki/v1.2.3-gabc`, but
/// not where it is part of a longer number, as in `11.2.3` or `1.2.34`.
fn without_version(text: &str) -> String {
    let mut redacted = String::with_capacity(text.len());
    let mut copied = 0;
    for (start, _) in text.match_indices(VERSION) {
        let end = start + VERSION.len();
        if continues_number(text[..start].chars().rev()) || continues_number(text[end..].chars()) {
            continue;
        }
        redacted.push_str(&text[copied..start]);
        redacted.push_str(VERSION_PLACEHOLDER);
        copied = end;
    }
    redacted.push_str(&text[copied..]);
    redacted
}

/// Whether the characters leading away from a match carry on its number.
fn continues_number(mut away: impl Iterator<Item = char>) -> bool {
    match away.next() {
        Some('.') => away.next().is_some_and(|c| c.is_ascii_digit()),
        next => next.is_some_and(|c| c.is_ascii_digit()),
    }
}

#[derive(Debug)]
pub enum Line {
    Sent(Value),
    Received(Value),
    /// Stdout that is not JSON, like `-p` text output.
    Raw(String),
}

impl Line {
    fn value(&self) -> Option<&Value> {
        match self {
            Self::Sent(value) | Self::Received(value) => Some(value),
            Self::Raw(_) => None,
        }
    }
}

pub struct Run {
    exit_code: Option<i32>,
    transcript: Vec<Line>,
    stderr: String,
}

impl Run {
    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code
    }

    pub fn stderr(&self) -> &str {
        &self.stderr
    }

    pub fn received(&self) -> impl Iterator<Item = &Value> {
        self.transcript.iter().filter_map(|line| match line {
            Line::Received(value) => Some(value),
            Line::Sent(_) | Line::Raw(_) => None,
        })
    }

    fn reported_session_id(&self) -> Option<String> {
        self.transcript.iter().find_map(|line| match line {
            Line::Received(value) => value
                .get(SESSION_ID_FIELD)
                .and_then(Value::as_str)
                .map(str::to_owned),
            Line::Sent(_) | Line::Raw(_) => None,
        })
    }
}

/// The binary on the other end of stdio. Lines are recorded in the order the
/// test consumes them, and the test only sends after the answer it waits for,
/// so the transcript reads the same on every run.
pub struct Peer {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: Receiver<String>,
    stderr: Option<JoinHandle<String>>,
    transcript: Vec<Line>,
    keep: fn(&mut Value) -> bool,
}

impl Peer {
    pub fn spawn(command: Command) -> Self {
        Self::spawn_filtered(command, |_| true)
    }

    /// Reads like `head`: stdout is closed by the time the test gets the line
    /// `last` accepts.
    pub fn spawn_until(command: Command, last: fn(&str) -> bool) -> Self {
        Self::start(command, |_| true, last)
    }

    /// `keep` may normalize a message in place, and drops it from the
    /// transcript and from every wait by answering `false`.
    pub fn spawn_filtered(command: Command, keep: fn(&mut Value) -> bool) -> Self {
        Self::start(command, keep, |_| false)
    }

    fn start(mut command: Command, keep: fn(&mut Value) -> bool, last: fn(&str) -> bool) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect(SPAWN_FAILED);
        let stdout = child.stdout.take().expect(SPAWN_FAILED);
        let mut stderr = child.stderr.take().expect(SPAWN_FAILED);
        let (lines_tx, lines) = channel();
        thread::spawn(move || {
            let mut lines = BufReader::new(stdout).lines();
            while let Some(Ok(line)) = lines.next() {
                if last(&line) {
                    drop(lines);
                    let _ = lines_tx.send(line);
                    break;
                }
                if lines_tx.send(line).is_err() {
                    break;
                }
            }
        });
        let stderr = thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        Self {
            stdin: child.stdin.take(),
            child,
            stdout: lines,
            stderr: Some(stderr),
            transcript: Vec::new(),
            keep,
        }
    }

    pub fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect(STDIN_CLOSED);
        writeln!(stdin, "{message}")
            .and_then(|()| stdin.flush())
            .expect(STDIN_CLOSED);
        self.transcript.push(Line::Sent(message));
    }

    /// Sends a line that is no JSON, unrecorded.
    pub fn send_raw(&mut self, line: &[u8]) {
        let stdin = self.stdin.as_mut().expect(STDIN_CLOSED);
        stdin
            .write_all(line)
            .and_then(|()| stdin.flush())
            .expect(STDIN_CLOSED);
    }

    /// Records every message up to the first one `wanted` accepts, and
    /// returns that one.
    pub fn expect(&mut self, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        loop {
            let message = self.receive(what);
            self.transcript.push(Line::Received(message.clone()));
            if wanted(&message) {
                return message;
            }
        }
    }

    /// Waits for one message per matcher, in any order, like an interrupt's
    /// answer racing the end of the run it stopped. Other messages are recorded
    /// as they come and the matched ones last, in matcher order, so the
    /// transcript does not depend on the race.
    pub fn expect_unordered(
        &mut self,
        what: &str,
        wanted: &[&dyn Fn(&Value) -> bool],
    ) -> Vec<Value> {
        let mut matched: Vec<Option<Value>> = vec![None; wanted.len()];
        while matched.iter().any(Option::is_none) {
            let message = self.receive(what);
            let slot = wanted
                .iter()
                .zip(&matched)
                .position(|(wanted, found)| found.is_none() && wanted(&message));
            match slot {
                Some(slot) => matched[slot] = Some(message),
                None => self.transcript.push(Line::Received(message)),
            }
        }
        let matched: Vec<Value> = matched.into_iter().flatten().collect();
        self.transcript
            .extend(matched.iter().cloned().map(Line::Received));
        matched
    }

    /// Closes stdin, which ends every mode, and records what is left.
    pub fn finish(mut self) -> Run {
        drop(self.stdin.take());
        self.ended()
    }

    /// Tells it to go by `signal`, with its stdin still open.
    #[cfg(unix)]
    pub fn signalled(self, signal: Signal) -> Run {
        kill_process(Pid::from_child(&self.child), signal).expect(SPAWN_FAILED);
        self.ended()
    }

    /// Waits until it is gone by itself, with its stdin still open.
    pub fn ended(mut self) -> Run {
        loop {
            match self.stdout.recv_timeout(HANG_GUARD) {
                Ok(line) => {
                    if let Some(message) = self.parse(line) {
                        self.transcript.push(Line::Received(message));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    panic!("{NEVER_EXITED}: {:#?}", self.transcript)
                }
            }
        }
        let status = self.child.wait().expect(SPAWN_FAILED);
        let stderr = self
            .stderr
            .take()
            .map(|reader| reader.join().unwrap_or_default())
            .unwrap_or_default();
        Run {
            exit_code: status.code(),
            transcript: mem::take(&mut self.transcript),
            stderr,
        }
    }

    /// The next message `keep` lets through, unrecorded.
    fn receive(&mut self, what: &str) -> Value {
        loop {
            let line = self
                .stdout
                .recv_timeout(HANG_GUARD)
                .unwrap_or_else(|e| panic!("{NEVER_ARRIVED} {what} ({e}): {:#?}", self.transcript));
            if let Some(message) = self.parse(line) {
                return message;
            }
        }
    }

    /// Stdout that is not JSON is recorded here, as it cannot be waited for.
    fn parse(&mut self, line: String) -> Option<Value> {
        let Ok(mut message) = serde_json::from_str::<Value>(&line) else {
            self.transcript.push(Line::Raw(line));
            return None;
        };
        (self.keep)(&mut message).then_some(message)
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}
