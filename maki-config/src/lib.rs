use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::iter;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use arc_swap::ArcSwap;
use globset::{GlobBuilder, GlobMatcher, GlobSet, GlobSetBuilder};
use jiff::SignedDuration;
use maki_config_macro::{ConfigSection, Merge};
use maki_storage::lock::{Lock, LockError};
use maki_storage::sessions::{SessionMeta, StoredThinking, ThinkingParseError};
use maki_storage::{StateDir, paths};
use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};
use strum::VariantArray;
use thiserror::Error;
use tracing::warn;

pub const PROJECT_DIR: &str = ".maki";
const PERMISSIONS_FILE: &str = "permissions.toml";
const ENV_FILE: &str = ".env";
const UNATTENDED_WAIT: &str = "wait";
/// A week. Anything longer acts like `wait`, and the cap keeps every
/// deadline in the clock's range.
const MAX_DENY_AFTER_HOURS: u64 = 7 * 24;
const SECS_PER_HOUR: u64 = 60 * 60;
const MAX_DENY_AFTER: Duration = Duration::from_secs(MAX_DENY_AFTER_HOURS * SECS_PER_HOUR);
const PERMISSION_FILES_BUSY: &str = "another change to the permissions files has not ended yet";
pub const UNTRUSTED_PROJECT_WRITE: &str =
    "folder is not trusted, so nothing was saved to .maki/permissions.toml";
const FILE_SKIPPED: &str = "permissions file not loaded, correct it for its rules to count";
const MISTAKE_IN: &str = "mistake in";
/// Ends the fault of a section that is [`PermissionsFileConfig::in_doubt`].
const ONLY_DENIES: &str = ". Until you correct it, only what this section denies counts";
const SECTION_IN_DOUBT: &str = "has a mistake that you have to correct in the file first";
const MAX_FAULT_CHARS: usize = 400;
const NOT_A_SECTION: &str = "not a [section]";
const NOT_A_DEFAULT: &str = "not one of allow, deny and prompt";
const NOT_PATTERNS: &str = "needs a list like [\"git *\", \"ls *\"], or true for every call";
const NOT_MCP_TOOLS: &str = "needs a list like [\"search\"], or [\"*\"] for every tool";
const UNKNOWN_KEY: &str = "unknown key";

/// Held across each read-modify-write of [`change_permission_files`], so always-answers
/// from any session or tab of this process land one after another instead of
/// the last write dropping the others.
static PERMISSION_WRITE: Mutex<()> = Mutex::new(());
/// Keeps other maki processes out for as long, whichever file they change. It is
/// in the state directory, since a project gets no file but the one asked for.
const PERMISSION_LOCK: &str = "permissions.lock";
/// How often a held lock is tried, a quarter of a second each. Its holder only
/// rewrites one small file, which takes longer on a slow disk alone.
const PERMISSION_LOCK_TRIES: usize = 8;

/// The model settings a loaded `Config` leaves for resolution to read. A
/// config load installs both halves and a reload replaces them together, so a
/// load path cannot set the ceiling and forget the table, or the reverse.
#[derive(Debug, Clone, Default)]
struct ModelSettings {
    ceiling: Option<u32>,
    models: BTreeMap<String, ModelDefaults>,
}

static MODEL_SETTINGS: LazyLock<ArcSwap<ModelSettings>> =
    LazyLock::new(|| ArcSwap::from_pointee(ModelSettings::default()));

/// Model resolution reads this rather than a `Config`, because
/// `maki-providers` resolves a model without holding one.
pub fn install_model_settings(ceiling: Option<u32>, models: BTreeMap<String, ModelDefaults>) {
    MODEL_SETTINGS.store(Arc::new(ModelSettings { ceiling, models }));
}

/// The installed global ceiling, `None` when this process has none.
pub fn context_ceiling() -> Option<u32> {
    MODEL_SETTINGS.load().ceiling
}

/// The `provider.models` entry under `spec`'s own key, `None` when it has none.
pub fn model_entry(spec: &str) -> Option<ModelDefaults> {
    MODEL_SETTINGS.load().models.get(spec).cloned()
}

/// The `provider.models` entry under a provider slug's key.
pub fn provider_entry(provider: &str) -> Option<ModelDefaults> {
    MODEL_SETTINGS.load().models.get(provider).cloned()
}

/// The level `provider.models` pins for `spec`: its own entry first, then the
/// one for the provider it names. A field an entry leaves out falls through to
/// the entry below it, the way the window does.
pub fn model_thinking_default(spec: &str) -> Option<StoredThinking> {
    let provider = spec.split_once('/').map_or(spec, |(provider, _)| provider);
    model_entry(spec)
        .and_then(|entry| entry.thinking)
        .or_else(|| provider_entry(provider).and_then(|entry| entry.thinking))
}

pub mod project;
pub use project::{GatedFile, ProjectConfig, policy_grant};

pub mod providers;

pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 50 * 1024;
pub const DEFAULT_MAX_OUTPUT_LINES: usize = 2000;
pub const DEFAULT_FLASH_DURATION_MS: u64 = 1500;
pub const DEFAULT_TYPEWRITER_MS_PER_CHAR: u64 = 4;
/// macOS terminals already send more wheel events the faster you scroll, so
/// one line per event is enough there.
pub const DEFAULT_MOUSE_SCROLL_LINES: u32 = if cfg!(target_os = "macos") { 1 } else { 3 };
pub const DEFAULT_MAX_INPUT_LINES: u32 = 20;
pub const DEFAULT_THINKING_LINES: usize = 3;
const NEVER_COLLAPSE_THINKING: i64 = -1;
const THINKING_LINES_RANGE: &str =
    "thinking_lines must be -1 (never collapse), 0 (header only) or a row count";

pub const MIN_MAX_INPUT_LINES: u32 = 1;

pub const MAX_SERVER_NAME_LEN: usize = 64;

pub const DEFAULT_MAX_CONTINUATION_TURNS: u32 = 3;
pub const DEFAULT_COMPACTION_BUFFER: CompactionBuffer = CompactionBuffer::Percent(20);
/// Off until the kept tail has proven itself. 20k tokens is the size pi keeps.
pub const DEFAULT_COMPACTION_KEEP_RECENT: u32 = 0;
/// What one turn asks to generate. A number of maki's own choosing rather than
/// "whatever the window can spare", because the latter ties the output cap to a
/// prompt estimate, and an estimate that reads low buys a rejection from every
/// server enforcing `prompt + max_tokens <= context_window`.
///
/// An answer allowance, not a ceiling on the request: a turn asks for more
/// where an effort level needs the room.
pub const DEFAULT_MAX_TURN_OUTPUT: u32 = 32_768;

pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;
pub const DEFAULT_LOW_SPEED_TIMEOUT_SECS: u64 = 120;
pub const DEFAULT_STREAM_TIMEOUT_SECS: u64 = 300;

pub const DEFAULT_RETRY_BASE_MS: u64 = 2_000;
/// Server errors are retried for as long as they last, so this cap sets the
/// pace of a long outage: a minute between tries is around 180 requests over
/// three hours, where the old eight seconds would have sent around 1350.
pub const DEFAULT_RETRY_MAX_MS: u64 = 60_000;
pub const DEFAULT_MAX_TIMEOUT_RETRIES: u32 = 10;
/// Spent only on rate limits the server sent no `Retry-After` for, which is how
/// a spend cap reads, and that one does not clear for the rest of the billing
/// period.
pub const DEFAULT_MAX_RETRIES: u32 = 5;

pub const DEFAULT_MAX_LOG_BYTES_MB: u64 = 200;
pub const DEFAULT_MAX_LOG_FILES: u32 = 10;
pub const DEFAULT_INPUT_HISTORY_SIZE: usize = 100;

pub const MIN_OUTPUT_BYTES: usize = 1024;
pub const MIN_OUTPUT_LINES: usize = 10;
pub const MIN_MAX_CONTINUATION_TURNS: u32 = 1;
pub const MIN_COMPACTION_BUFFER: u32 = 1_000;
pub const MIN_MAX_TURN_OUTPUT: u32 = 1_024;
const MAX_COMPACTION_PERCENT: u8 = 99;
const COMPACTION_BUFFER_EXPECTED: &str =
    r#"a token count (e.g. 12000) or a percent of the context window (e.g. "20%")"#;
pub const MIN_MOUSE_SCROLL_LINES: u32 = 1;
pub const MIN_MAX_LOG_BYTES_MB: u64 = 1;
pub const MIN_MAX_LOG_FILES: u32 = 1;
pub const MIN_INPUT_HISTORY_SIZE: usize = 10;
pub const MIN_CONNECT_TIMEOUT_SECS: u64 = 1;
pub const MIN_LOW_SPEED_TIMEOUT_SECS: u64 = 1;
pub const MIN_STREAM_TIMEOUT_SECS: u64 = 10;

pub const MIN_RETRY_BASE_MS: u64 = 1;
pub const MIN_RETRY_MAX_MS: u64 = 1;

pub const DEFAULT_BUILTINS: &[&str] = &[
    "ask_notify",
    "bash",
    "batch",
    "code_execution",
    "compaction",
    "completion",
    "deepseek",
    "edit",
    "glob",
    "grep",
    "index",
    "languages",
    "list",
    "memory",
    "mistral",
    "openrouter",
    "question",
    "read",
    "regolo",
    "requesty",
    "sessions",
    "skill",
    "synthetic",
    "task",
    "tensorx",
    "thinking",
    "todo_write",
    "view_image",
    "webfetch",
    "websearch",
    "write",
];

/// The [`DEFAULT_BUILTINS`] that declare a provider and register no tool, so
/// their names stay free for MCP servers and are not valid tool names.
pub const PROVIDER_BUILTINS: &[&str] = &[
    "deepseek",
    "mistral",
    "openrouter",
    "regolo",
    "requesty",
    "synthetic",
    "tensorx",
];

/// The [`DEFAULT_BUILTINS`] that only add UI, commands or slot layers and
/// register no tool, so their names stay free for MCP servers and are not valid tool names.
pub const NON_TOOL_BUILTINS: &[&str] = &[
    "ask_notify",
    "compaction",
    "completion",
    "languages",
    "sessions",
    "thinking",
];

/// Tools the edit plugin provides alongside `edit`, toggled through its options.
pub const EDIT_SUB_TOOLS: &[&str] = &["edit_lines", "insert_lines", "multiedit"];

pub const FILE_WRITE_TOOLS: &[&str] = &["write", "edit", "multiedit", "edit_lines", "insert_lines"];

const WILDCARD_LABEL: &str = "*.";
const WILDCARD_TABLE: &str = "*";
const MCP_TABLE: &str = "mcp";
const DEFAULT_KEY: &str = "default";
const LABEL_SEPARATOR: char = '.';
const WILDCARD: char = '*';
const PORT_SEPARATOR: char = ':';

/// A capability a lua plugin can hold. Declared in `plugin.toml`, recorded in
/// the package approval store, and named on every guarded `maki.*` function.
///
/// It lives here rather than in `maki-lua` so the tool layer can name the
/// permission a tool exposes without pulling in the lua runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, VariantArray)]
pub enum Permission {
    FsRead,
    FsWrite,
    Net,
    Run,
    Env,
    Agent,
    SessionRead,
    SessionWrite,
    SessionSettings,
    Input,
}

impl Permission {
    /// Derived from the enum, because reading a manifest, rendering the docs
    /// and sizing a permission set all walk this, and a hand-written list is
    /// the one place a new variant gets forgotten.
    pub const ALL: &'static [Permission] = <Permission as VariantArray>::VARIANTS;

    /// A permission set is an array this long, indexed by `Permission as
    /// usize`, which is the position in [`Permission::ALL`] since both follow
    /// declaration order.
    pub const COUNT: usize = Permission::ALL.len();

    /// Parses the name used in `plugin.toml` and in the approval store.
    ///
    /// Both use one spelling on purpose. If an approval were recorded under a
    /// different name from the request, `intersect` would silently never
    /// match, and every managed package would run with nothing granted.
    pub fn from_key(key: &str) -> Option<Self> {
        Permission::ALL
            .iter()
            .copied()
            .find(|p| p.manifest_key() == key)
    }

    pub const fn manifest_key(self) -> &'static str {
        match self {
            Permission::FsRead => "fs_read",
            Permission::FsWrite => "fs_write",
            Permission::Net => "net",
            Permission::Run => "run",
            Permission::Env => "env",
            Permission::Agent => "agent",
            Permission::SessionRead => "session_read",
            Permission::SessionWrite => "session_write",
            Permission::SessionSettings => "session_settings",
            Permission::Input => "input",
        }
    }

    /// What the permission covers, in the words the reference renders. The
    /// boundaries live here so there is one answer to "which guard does this
    /// function belong under".
    pub const fn describes(self) -> &'static str {
        match self {
            Permission::FsRead => "reading files, and locating the directories maki keeps them in",
            Permission::FsWrite => "creating, changing, and removing files",
            Permission::Net => "outbound network requests",
            Permission::Run => "starting processes",
            Permission::Env => "reading the process environment, where secrets live",
            Permission::Agent => {
                "starting model turns: prompting a chat, or running its own sessions"
            }
            Permission::SessionRead => {
                "reading conversation content: session history, the chat input draft, and the content fields of events"
            }
            Permission::SessionWrite => {
                "adding to, removing, or creating conversation content: new sessions, prompts, notices, and deleting sessions or task transcripts"
            }
            Permission::SessionSettings => {
                "changing how a session runs without touching its content: mode, title, model, thinking, fast mode, working directory, and workflow"
            }
            Permission::Input => "changing the chat input, which is what your next Enter sends",
        }
    }
}

impl std::fmt::Display for Permission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.manifest_key())
    }
}

/// Matches a host and port against a plugin manifest's `net_hosts`. It lives
/// next to [`Permission`] because the network sandbox and the provider
/// registry both read the same list, and they must never disagree about it.
///
/// A pattern is an exact host, or a leading `*.` meaning "any subdomain of".
/// The wildcard never covers the bare domain or half a label, so
/// `*.example.com` takes `api.example.com` but not `example.com` or
/// `evilexample.com`. A pattern may end in `:port` to allow only that port.
/// Without one it allows every port, which is what lists written before ports
/// existed meant.
///
/// Both sides are canonicalised first, so `evil.test.` and `evil.test` are
/// the same host no matter which side spells it with the trailing dot.
pub fn host_allowed(host: &str, port: u16, patterns: &[String]) -> bool {
    let host = canonical_host(host);
    patterns
        .iter()
        .filter_map(|pattern| host_pattern(pattern))
        .any(|(pattern, allowed_port)| {
            allowed_port.is_none_or(|allowed| allowed == port)
                && match pattern.strip_prefix(WILDCARD_LABEL) {
                    Some(domain) => is_subdomain_of(host, domain),
                    None => host == pattern,
                }
        })
}

pub fn is_valid_host_pattern(pattern: &str) -> bool {
    host_pattern(pattern).is_some()
}

/// `None` means the pattern grants nothing. A bare `*.` would read as
/// "anywhere" and a `*` inside a name can never match a real host. Both look
/// like typos, and a list is a grant, so a typo must not open anything.
fn host_pattern(pattern: &str) -> Option<(&str, Option<u16>)> {
    let (host, port) = split_host_port(pattern)?;
    let host = canonical_host(host);
    let domain = host.strip_prefix(WILDCARD_LABEL).unwrap_or(host);
    (!domain.is_empty() && !domain.contains(WILDCARD)).then_some((host, port))
}

/// Reads `host`, `host:port` or `[v6]:port`, the one grammar both `net_hosts`
/// and `net.allowed_private_hosts` use. A bare `::1` has too many colons to
/// carry a port, so it is all host.
///
/// A broken port (`x`, `0`, empty) fails the whole entry. Dropping just the
/// port would quietly turn a typo into "every port".
pub fn split_host_port(entry: &str) -> Option<(&str, Option<u16>)> {
    let (host, port) = match entry.strip_prefix('[') {
        Some(rest) => match rest.split_once(']')? {
            (host, "") => (host, None),
            (host, tail) => (host, Some(tail.strip_prefix(PORT_SEPARATOR)?)),
        },
        None => match entry.rsplit_once(PORT_SEPARATOR) {
            Some((host, port)) if !host.contains(PORT_SEPARATOR) => (host, Some(port)),
            _ => (entry, None),
        },
    };
    if host.is_empty() {
        return None;
    }
    let port = match port {
        Some(port) => Some(port.parse::<NonZeroU16>().ok()?.get()),
        None => None,
    };
    Some((host, port))
}

/// `url::Url` already lowercases and punycodes hosts, so only two spellings
/// are left to fold: the trailing root dot, and the brackets a URL puts
/// around an IPv6 address.
fn canonical_host(host: &str) -> &str {
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    host.strip_suffix(LABEL_SEPARATOR).unwrap_or(host)
}

fn is_subdomain_of(host: &str, domain: &str) -> bool {
    host.strip_suffix(domain)
        .is_some_and(|label| label.len() > 1 && label.ends_with(LABEL_SEPARATOR))
}

#[derive(Debug, Clone, Copy)]
pub enum ConfigValue {
    Bool(bool),
    U64(u64),
    Str(&'static str),
}

impl ConfigValue {
    pub fn format_default(&self) -> String {
        match self {
            Self::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            Self::U64(v) => v.to_string(),
            Self::Str(s) => (*s).to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ConfigField {
    pub name: &'static str,
    pub ty: &'static str,
    pub default: ConfigValue,
    pub min: Option<u64>,
    pub env: Option<&'static str>,
    pub description: &'static str,
}

pub const TOP_LEVEL_FIELDS: &[ConfigField] = &[
    ConfigField {
        name: "always_yolo",
        ty: "bool",
        default: ConfigValue::Bool(false),
        min: None,
        env: None,
        description: "Start every session with YOLO mode (skip permission prompts, deny rules still apply)",
    },
    ConfigField {
        name: "always_fast",
        ty: "bool",
        default: ConfigValue::Bool(false),
        min: None,
        env: None,
        description: "Start every session with fast mode (Anthropic Opus or eligible Codex subscription models, ignored elsewhere)",
    },
    ConfigField {
        name: "always_workflow",
        ty: "bool",
        default: ConfigValue::Bool(false),
        min: None,
        env: None,
        description: "Start every session with workflow mode (task callable inside code_execution)",
    },
    ConfigField {
        name: "always_thinking",
        ty: "bool | string",
        default: ConfigValue::Str("none"),
        min: None,
        env: None,
        description: "Thinking level of every new session: true/\"adaptive\", false/\"off\", \"minimal\" to \"max\", or a token budget. Unset, new sessions start at the last `/thinking` level. [`provider.models`](#provider-models) can override it per model",
    },
    ConfigField {
        name: "context_window",
        ty: "u32",
        default: ConfigValue::Str("none"),
        min: None,
        env: None,
        description: "Ceiling in tokens for every provider that sets no `context_window` of its own. See [window size](/docs/context/#window-size)",
    },
    ConfigField {
        name: "unattended_asks",
        ty: "string | table",
        default: ConfigValue::Str(UNATTENDED_WAIT),
        min: None,
        env: None,
        description: "What a session does with a permission prompt or question that no attached client can answer. `\"wait\"` keeps it open until a client that can answer attaches. `{ deny_after = \"10m\" }` denies it after that long, at most `168h`. `maki -p` denies at once. The bundled [`ask_notify`](/docs/configuration/#plugins-ask-notify) plugin can notify you while it waits",
    },
];

/// `unattended_asks`: what a hosted session does with an ask no attached
/// client can answer (decision 7 of the remote design).
#[derive(Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(try_from = "UnattendedAsksSpec")]
pub enum UnattendedAsks {
    /// Until a client that can answer attaches.
    #[default]
    Wait,
    /// Denied once it waited this long with nobody to answer it.
    DenyAfter(Duration),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum UnattendedAsksSpec {
    Mode(String),
    Deny(DenyAfterSpec),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DenyAfterSpec {
    deny_after: String,
}

impl TryFrom<UnattendedAsksSpec> for UnattendedAsks {
    type Error = String;

    fn try_from(spec: UnattendedAsksSpec) -> Result<Self, Self::Error> {
        match spec {
            UnattendedAsksSpec::Mode(mode) if mode == UNATTENDED_WAIT => Ok(Self::Wait),
            UnattendedAsksSpec::Mode(mode) => Err(format!(
                "unattended_asks must be \"{UNATTENDED_WAIT}\" or {{ deny_after = \"<duration>\" }}, got {mode:?}"
            )),
            UnattendedAsksSpec::Deny(DenyAfterSpec { deny_after }) => {
                let after = deny_after
                    .parse::<SignedDuration>()
                    .ok()
                    .and_then(|after| Duration::try_from(after).ok())
                    .ok_or_else(|| {
                        format!(
                            "unattended_asks.deny_after must be a duration like \"90s\" or \"10m\", got {deny_after:?}"
                        )
                    })?;
                if after > MAX_DENY_AFTER {
                    return Err(format!(
                        "unattended_asks.deny_after must be at most {MAX_DENY_AFTER_HOURS}h, got {deny_after:?}. Use \"{UNATTENDED_WAIT}\" to never deny"
                    ));
                }
                Ok(Self::DenyAfter(after))
            }
        }
    }
}

/// Expand `${VAR}` references in a config value from the process environment.
/// A variable that is unset OR set to empty fails with `Err(var)`, so callers
/// reject the whole value instead of sending a partially expanded one (e.g.
/// `Bearer ` with nothing after it). An unterminated `${` passes through
/// literally; there is no escape syntax for a literal `${`.
pub fn expand_env(value: &str) -> Result<String, String> {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find('}') {
            Some(end) => {
                let var = &after[..end];
                match std::env::var(var) {
                    Ok(v) if !v.is_empty() => out.push_str(&v),
                    _ => return Err(var.to_string()),
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// The variable names [`expand_env`] would look up in `value`.
pub fn env_var_refs(value: &str) -> impl Iterator<Item = &str> {
    value
        .split("${")
        .skip(1)
        .filter_map(|part| part.split_once('}').map(|(var, _)| var))
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("invalid config: {section}.{field} = {value} is below minimum ({min})")]
    BelowMinimum {
        section: &'static str,
        field: &'static str,
        value: u64,
        min: u64,
    },
    #[error("invalid config: always_thinking: {0}")]
    Thinking(#[from] ThinkingParseError),
    #[error("invalid config: provider.models.{model}.thinking: {source}")]
    ModelThinking {
        model: String,
        #[source]
        source: ThinkingParseError,
    },
    #[error(
        "invalid config: plugins.{plugin}: no bundled plugin or installed \
         package is named \"{plugin}\" (available: {valid})"
    )]
    UnknownPlugin { plugin: String, valid: String },
    #[error("invalid config: provider.{field} contains invalid glob pattern `{pattern}`: {source}")]
    InvalidModelPattern {
        field: &'static str,
        pattern: String,
        #[source]
        source: globset::Error,
    },
    #[error("invalid config: trust.paths contains invalid glob pattern `{pattern}`: {source}")]
    InvalidTrustPattern {
        pattern: String,
        #[source]
        source: globset::Error,
    },
    #[error(
        "invalid config: instructions.overrides contains invalid glob pattern `{pattern}`: {source}"
    )]
    InvalidOverridePattern {
        pattern: String,
        #[source]
        source: globset::Error,
    },
}

fn check(
    section: &'static str,
    field: &'static str,
    value: u64,
    min: u64,
) -> Result<(), ConfigError> {
    if value < min {
        return Err(ConfigError::BelowMinimum {
            section,
            field,
            value,
            min,
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingDisplay {
    #[default]
    Summarized,
    Updates,
}

#[derive(Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(untagged)]
pub enum AlwaysThinking {
    Toggle(bool),
    Budget(u32),
    Mode(String),
}

impl AlwaysThinking {
    fn resolve(self) -> Result<StoredThinking, ThinkingParseError> {
        match self {
            Self::Toggle(true) => Ok(StoredThinking::Adaptive),
            Self::Toggle(false) => Ok(StoredThinking::Off),
            Self::Budget(n) => StoredThinking::parse_setting(&n.to_string()),
            Self::Mode(s) => StoredThinking::parse_setting(&s),
        }
    }
}

/// One `provider.models` entry as written. Its key is a provider slug or a
/// qualified `provider/model-id` spec.
#[derive(Deserialize, Debug, Clone, Default, PartialEq, Eq, Merge)]
#[serde(default, deny_unknown_fields)]
pub struct ModelFileConfig {
    pub thinking: Option<AlwaysThinking>,
    pub context_window: Option<u32>,
}

/// One `provider.models` entry, resolved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelDefaults {
    pub thinking: Option<StoredThinking>,
    pub context_window: Option<u32>,
}

/// The `always_*` knobs that seed a session's own toggles.
///
/// One value, so every entry point that starts a session (TUI, `-p`, the SDK,
/// ACP) takes the whole set at once. A knob that lives here cannot be honoured
/// by one frontend and dropped by another, which is how `always_thinking` once
/// reached the TUI and nobody else.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionDefaults {
    pub fast: bool,
    pub workflow: bool,
    pub thinking: Option<StoredThinking>,
}

impl SessionDefaults {
    /// Seeds a session that has not spoken yet. An unset knob means "no
    /// opinion" and leaves the session's own toggle alone, so a `/fast` from an
    /// earlier run survives a config that never mentions it.
    ///
    /// `spec` picks the level `provider.models` pins for that model, which
    /// beats `always_thinking` and the level a previous `/thinking` left.
    /// `RequestOptions::clamped` stays the gate for what the model can honour,
    /// and the model can still change after this runs.
    ///
    /// A level the user picked for the session beats all of it. Seeding can run
    /// again on a tab that has not spoken yet, so that flag is what keeps a
    /// config reload from putting an entry over a `/thinking`.
    /// The level a session on `spec` runs with, or `None` when nothing states
    /// one. Opening a session and switching the model mid-session both resolve
    /// through this, so the two cannot disagree about what the config asks for.
    pub fn thinking_for(&self, spec: &str) -> Option<StoredThinking> {
        model_thinking_default(spec).or(self.thinking)
    }

    pub fn seed(self, meta: &mut SessionMeta, spec: &str) {
        meta.fast |= self.fast;
        meta.workflow |= self.workflow;
        if meta.thinking_explicit {
            return;
        }
        if let Some(thinking) = self.thinking_for(spec) {
            meta.thinking = Some(thinking);
        }
    }
}

#[derive(Deserialize, Default, Debug, Merge)]
#[serde(default, deny_unknown_fields)]
pub struct RawConfig {
    pub always_yolo: Option<bool>,
    pub always_fast: Option<bool>,
    pub always_workflow: Option<bool>,
    pub always_thinking: Option<AlwaysThinking>,
    /// Ceiling for every model that does not state its own window. A
    /// provider's `context_window` replaces it for that provider.
    pub context_window: Option<u32>,
    pub unattended_asks: Option<UnattendedAsks>,
    #[serde(default)]
    #[merge(nested)]
    pub ui: UiFileConfig,
    #[merge(nested)]
    pub agent: AgentFileConfig,
    #[merge(nested)]
    pub provider: ProviderFileConfig,
    #[merge(nested)]
    pub storage: StorageFileConfig,
    #[merge(nested)]
    pub net: NetFileConfig,
    #[merge(nested)]
    pub trust: TrustFileConfig,
    #[merge(nested)]
    pub instructions: InstructionsFileConfig,
    #[merge(nested)]
    pub telemetry: TelemetryConfig,
    #[merge(with = merge_plugins)]
    pub plugins: HashMap<String, PluginFileConfig>,
}

fn merge_plugins(
    base: &mut HashMap<String, PluginFileConfig>,
    overlay: HashMap<String, PluginFileConfig>,
) {
    for (name, plugin) in overlay {
        let entry = base.entry(name).or_default();
        if plugin.enabled.is_some() {
            entry.enabled = plugin.enabled;
        }
        entry.opts.extend(plugin.opts);
    }
}

/// A project file adds its own models beside the global ones, so a project
/// entry for one model leaves the global ones for the rest alone. An entry for
/// a key both files set fills in only the fields it names, which is what the
/// lookup does at runtime, so a project that pins a window for one model keeps
/// the level the global file gave it.
fn merge_provider_models(
    base: &mut Option<BTreeMap<String, ModelFileConfig>>,
    overlay: Option<BTreeMap<String, ModelFileConfig>>,
) {
    let Some(overlay) = overlay else { return };
    let base = base.get_or_insert_with(BTreeMap::new);
    for (key, entry) in overlay {
        match base.get_mut(&key) {
            Some(current) => current.merge(entry),
            None => {
                base.insert(key, entry);
            }
        }
    }
}

impl RawConfig {
    /// `packages` are the external package names discovery found. They are
    /// passed in rather than stored, because an installed package is host
    /// state: it is not written in any config file and must not survive a
    /// merge between two of them.
    pub fn into_config(self, packages: &[String]) -> Result<Config, ConfigError> {
        self.validate_plugin_tables(packages)?;
        let mut agent = AgentConfig::from_file(self.agent);
        agent.instructions = InstructionsConfig::from_file(self.instructions)?;
        Ok(Config {
            always_yolo: self.always_yolo.unwrap_or(false),
            context_window: self.context_window.filter(|window| *window > 0),
            unattended_asks: self.unattended_asks.unwrap_or_default(),
            session_defaults: SessionDefaults {
                fast: self.always_fast.unwrap_or(false),
                workflow: self.always_workflow.unwrap_or(false),
                thinking: self
                    .always_thinking
                    .map(AlwaysThinking::resolve)
                    .transpose()?,
            },
            ui: UiConfig::from_file(self.ui),
            agent,
            provider: ProviderConfig::from_file(self.provider)?,
            storage: StorageConfig::from_file(self.storage),
            net: NetConfig::from_file(self.net),
            trust: TrustConfig::from_file(self.trust)?,
            telemetry: self.telemetry,
            permissions: PermissionsConfig::default(),
            plugins: PluginsConfig::from_plugins_and_packages(self.plugins, packages),
        })
    }

    /// A `plugins.<name>` key that matches no bundled plugin is a typo or an
    /// old config, so fail loudly instead of letting it silently drift.
    fn validate_plugin_tables(&self, packages: &[String]) -> Result<(), ConfigError> {
        let mut unknown: Vec<&String> = self
            .plugins
            .keys()
            .filter(|name| !DEFAULT_BUILTINS.contains(&name.as_str()) && !packages.contains(name))
            .collect();
        unknown.sort();
        if let Some(&plugin) = unknown.first() {
            let mut valid: Vec<&str> = DEFAULT_BUILTINS.to_vec();
            valid.extend(packages.iter().map(String::as_str));
            valid.sort_unstable();
            return Err(ConfigError::UnknownPlugin {
                plugin: plugin.clone(),
                valid: valid.join(", "),
            });
        }
        Ok(())
    }
}

#[derive(Deserialize, Default, Debug)]
#[serde(default)]
pub struct PluginFileConfig {
    pub enabled: Option<bool>,
    /// Plugin-specific options passed through opaquely; each plugin declares
    /// and validates its own via `maki.api.register_options`.
    #[serde(flatten)]
    pub opts: JsonMap<String, JsonValue>,
}

/// `ui.theme`: a theme for each terminal background. A single name is
/// shorthand for the same theme on both.
#[derive(Deserialize, Debug, Clone)]
#[serde(from = "ThemeSpec")]
pub struct ThemePair {
    pub light: String,
    pub dark: String,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum ThemeSpec {
    Name(String),
    Pair { light: String, dark: String },
}

impl From<ThemeSpec> for ThemePair {
    fn from(spec: ThemeSpec) -> Self {
        match spec {
            ThemeSpec::Name(name) => Self {
                light: name.clone(),
                dark: name,
            },
            ThemeSpec::Pair { light, dark } => Self { light, dark },
        }
    }
}

impl ThemePair {
    pub fn name(&self, light_background: bool) -> &str {
        if light_background {
            &self.light
        } else {
            &self.dark
        }
    }

    pub fn follows_background(&self) -> bool {
        self.light != self.dark
    }
}

#[derive(Deserialize, Default, Debug, Merge)]
#[serde(default, deny_unknown_fields)]
pub struct UiFileConfig {
    pub splash_animation: Option<bool>,
    pub scrollbar: Option<bool>,
    pub inline_images: Option<bool>,
    pub notifications: Option<NotificationMethod>,
    pub program_status: Option<bool>,
    pub flash_duration_ms: Option<u64>,
    pub typewriter_ms_per_char: Option<u64>,
    pub mouse_scroll_lines: Option<u32>,
    pub thinking_lines: Option<ThinkingLines>,
    pub transparent_background: Option<bool>,
    pub theme: Option<ThemePair>,
    pub clock_format: Option<ClockFormat>,
    #[merge(nested_option)]
    pub tool_output_lines: Option<ToolOutputLinesFile>,
    pub max_input_lines: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingLines {
    Never,
    /// Rows as wrapped on screen, not source lines, so a long paragraph
    /// cannot sneak past the limit.
    Tail(usize),
}

impl<'de> Deserialize<'de> for ThinkingLines {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match i64::deserialize(deserializer)? {
            NEVER_COLLAPSE_THINKING => Ok(Self::Never),
            rows => usize::try_from(rows)
                .map(Self::Tail)
                .map_err(|_| D::Error::custom(THINKING_LINES_RANGE)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotificationMethod {
    #[default]
    Auto,
    Osc9,
    Bell,
    Notify,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionBuffer {
    Tokens(u32),
    Percent(u8),
}

impl CompactionBuffer {
    pub fn resolve(self, context_window: u32) -> u32 {
        match self {
            Self::Tokens(n) => n,
            Self::Percent(p) => (u64::from(context_window) * u64::from(p) / 100) as u32,
        }
    }
}

impl Serialize for CompactionBuffer {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Tokens(n) => s.serialize_u32(*n),
            Self::Percent(p) => s.collect_str(&format_args!("{p}%")),
        }
    }
}

impl<'de> Deserialize<'de> for CompactionBuffer {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct BufferVisitor;

        impl serde::de::Visitor<'_> for BufferVisitor {
            type Value = CompactionBuffer;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(COMPACTION_BUFFER_EXPECTED)
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                u32::try_from(v)
                    .ok()
                    .filter(|n| *n >= MIN_COMPACTION_BUFFER)
                    .map(CompactionBuffer::Tokens)
                    .ok_or_else(|| {
                        E::custom(format!(
                            "compaction_buffer must be at least {MIN_COMPACTION_BUFFER} tokens"
                        ))
                    })
            }

            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                self.visit_u64(u64::try_from(v).unwrap_or(0))
            }

            fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<Self::Value, E> {
                s.strip_suffix('%')
                    .and_then(|n| n.trim().parse::<u8>().ok())
                    .filter(|p| (1..=MAX_COMPACTION_PERCENT).contains(p))
                    .map(CompactionBuffer::Percent)
                    .ok_or_else(|| {
                        E::custom(format!(
                            "invalid compaction_buffer {s:?}: expected {COMPACTION_BUFFER_EXPECTED}"
                        ))
                    })
            }
        }

        d.deserialize_any(BufferVisitor)
    }
}

#[derive(Deserialize, Default, Debug, Merge)]
#[serde(default, deny_unknown_fields)]
pub struct AgentFileConfig {
    pub max_output_bytes: Option<usize>,
    pub max_output_lines: Option<usize>,
    pub max_continuation_turns: Option<u32>,
    pub max_turn_output: Option<u32>,
    pub compaction_buffer: Option<CompactionBuffer>,
    pub compaction_keep_recent: Option<u32>,
    pub compaction_instructions: Option<String>,
    pub post_compaction_instructions: Option<String>,
    pub stale_read_check: Option<bool>,
    pub rtk: Option<bool>,
    pub shell: Option<ShellPreference>,
    pub thinking_display: Option<ThinkingDisplay>,
}

#[derive(Deserialize, Default, Debug, Merge)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderFileConfig {
    pub default_model: Option<String>,
    pub allowed_models: Option<Vec<String>>,
    pub excluded_models: Option<Vec<String>>,
    pub connect_timeout_secs: Option<u64>,
    pub low_speed_timeout_secs: Option<u64>,
    pub stream_timeout_secs: Option<u64>,
    pub retry_base_ms: Option<u64>,
    pub retry_max_ms: Option<u64>,
    pub max_retries: Option<u32>,
    pub max_timeout_retries: Option<u32>,
    /// Per-model settings, keyed by provider slug or qualified spec.
    #[merge(with = merge_provider_models)]
    pub models: Option<BTreeMap<String, ModelFileConfig>>,
}

#[derive(Deserialize, Default, Debug, Merge)]
#[serde(default, deny_unknown_fields)]
pub struct NetFileConfig {
    pub allowed_private_hosts: Option<Vec<String>>,
}

/// Folder trust answered ahead of time. Only the global `init.lua` may set
/// this: a folder cannot vouch for itself, and `maki-lua` strips the table
/// from every other scope before it reaches here.
#[derive(Deserialize, Default, Debug, Merge)]
#[serde(default, deny_unknown_fields)]
pub struct TrustFileConfig {
    pub paths: Option<Vec<String>>,
    pub prompt: Option<bool>,
}

impl TrustFileConfig {
    /// Whether the file mentioned trust at all, so the scope that is not
    /// allowed to set it can warn about exactly the configs that tried.
    pub fn is_set(&self) -> bool {
        self.paths.is_some() || self.prompt.is_some()
    }
}

/// Which instruction files Maki loads. Only the global `init.lua` may set
/// this: a project file that could pick its own instructions would be
/// trusting itself, and `maki-lua` strips the table from every other scope
/// before it reaches here.
#[derive(Deserialize, Default, Debug, Clone, Merge)]
#[serde(default, deny_unknown_fields)]
pub struct InstructionsFileConfig {
    /// Replaces the built-in file list. An empty list loads no project
    /// instruction files at all; `AGENTS.local.md` still loads.
    pub files: Option<Vec<String>>,
    /// Per-checkout overrides of `files`, matched by local `path` glob, git
    /// `remote` glob, or both. The first matching entry wins.
    #[merge(with = replace_if_non_empty)]
    pub overrides: Vec<ProjectOverrideFileConfig>,
}

impl InstructionsFileConfig {
    /// Whether the file mentioned instructions at all, so the scope that is
    /// not allowed to set them can warn about exactly the configs that tried.
    pub fn is_set(&self) -> bool {
        self.files.is_some() || !self.overrides.is_empty()
    }
}

fn replace_if_non_empty<T>(base: &mut Vec<T>, overlay: Vec<T>) {
    if !overlay.is_empty() {
        *base = overlay;
    }
}

/// One entry of the `instructions.overrides` list: a per-checkout file list,
/// matched by local `path` glob, git `remote` glob, or both.
#[derive(Deserialize, Default, Debug, Clone)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectOverrideFileConfig {
    /// Glob matched against the canonical project root, like `trust.paths`.
    pub path: Option<String>,
    /// Glob matched against every git remote URL of the project, normalized
    /// to `host/path` (scheme, user, port and `.git` suffix removed).
    pub remote: Option<String>,
    /// The file list that applies when this entry matches. `None` keeps the
    /// global `files`.
    pub files: Option<Vec<String>>,
}

#[derive(Deserialize, Default, Debug, Merge)]
#[serde(default, deny_unknown_fields)]
pub struct StorageFileConfig {
    pub max_log_bytes_mb: Option<u64>,
    pub max_log_files: Option<u32>,
    pub input_history_size: Option<usize>,
}

#[derive(Debug, Clone, Default)]
struct PermissionsFileConfig {
    default: Option<DefaultEffect>,
    tools: HashMap<String, ToolPermissions>,
    mcp_rules: Vec<PermissionRule>,
    mcp_defaults: HashMap<ToolKey, DefaultEffect>,
    /// Sections with a wrong value. It may have been to forbid what the rest of the
    /// section allows, so no allow in there counts.
    in_doubt: HashSet<ToolKey>,
    /// The mistakes in the file. The user may think that they forbid something.
    faults: Vec<String>,
    /// The file cannot be read. Its only fault says why.
    is_skipped: bool,
}

impl PermissionsFileConfig {
    /// Its rules proper. The default of a server is none of them, though a viewer
    /// lists it as one.
    fn rules(&self) -> Vec<PermissionRule> {
        let mut rules = self.mcp_rules.clone();
        push_rules(&mut rules, &self.tools, Effect::Deny);
        push_rules(&mut rules, &self.tools, Effect::Allow);
        rules
    }

    /// An untrusted project may only restrict the agent, never widen it: keep
    /// explicit deny scopes and drop allow scopes plus every default, so the
    /// repository cannot set a fallback effect of its own.
    fn restrict_to_deny_scopes(&mut self) {
        self.default = None;
        self.mcp_defaults.clear();
        self.mcp_rules.retain(|rule| rule.effect == Effect::Deny);
        for perms in self.tools.values_mut() {
            perms.allow = None;
            perms.default = None;
        }
    }

    /// As [`insert_permission_entry`] saves it.
    fn add(&mut self, rule: PermissionRule) {
        if rule.tool.is_mcp() {
            // A file keeps no scope for them.
            let rule = PermissionRule {
                scope: None,
                ..rule
            };
            if !self.mcp_rules.contains(&rule) {
                self.mcp_rules.push(rule);
            }
            return;
        }
        let perms = self.tools.entry(rule.tool.to_string()).or_default();
        let scopes = perms.scopes_mut(rule.effect);
        match rule.scope {
            None => *scopes = Some(ScopeSet::All(true)),
            Some(scope) => match scopes {
                // It covers `scope`, and a list in its place would narrow it.
                Some(ScopeSet::All(true)) => {}
                Some(ScopeSet::Scopes(listed)) => {
                    if !listed.contains(&scope) {
                        listed.push(scope);
                    }
                }
                _ => *scopes = Some(ScopeSet::Scopes(vec![scope])),
            },
        }
    }

    /// As [`remove_permission_entry`] takes it out of the file.
    fn remove(&mut self, rule: &PermissionRule) {
        self.mcp_rules.retain(|listed| listed != rule);
        // The default of a server is listed as a rule of it.
        let default = DefaultEffect::from(rule.effect);
        self.mcp_defaults
            .retain(|server, had| *server != rule.tool || *had != default);
        let Some(perms) = self.tools.get_mut(&rule.tool.to_string()) else {
            return;
        };
        let scopes = perms.scopes_mut(rule.effect);
        match (scopes.as_mut(), &rule.scope) {
            (Some(ScopeSet::Scopes(listed)), Some(gone)) => listed.retain(|scope| scope != gone),
            (Some(ScopeSet::All(all)), None) => *all = false,
            _ => {}
        }
    }
}

impl<'de> Deserialize<'de> for PermissionsFileConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut table = toml::Table::deserialize(deserializer)?;
        drop_leftovers(&mut table);
        let mut file = Self::default();
        let faults = &mut file.faults;

        for (k, v) in &table {
            let name = k.escape_debug();
            if k == "default" {
                file.default = v.clone().try_into().ok();
                if file.default.is_none() {
                    faults.push(format!("{name} ({NOT_A_DEFAULT})"));
                }
                continue;
            }
            let Some(section) = v.as_table() else {
                faults.push(format!("{name} ({NOT_A_SECTION})"));
                continue;
            };
            if k == "mcp" {
                // TOML [mcp.server] creates nested table: mcp → {server → {...}}
                for (server, value) in section {
                    if let Some(server_table) = value.as_table() {
                        let is_in_doubt = parse_mcp_server_table(
                            server,
                            server_table,
                            &mut file.mcp_rules,
                            &mut file.mcp_defaults,
                            faults,
                        );
                        if is_in_doubt {
                            let server = server.as_str().into();
                            file.in_doubt.insert(ToolKey::McpServer { server });
                        }
                    } else {
                        faults.push(format!("[mcp] {} ({NOT_A_SECTION})", server.escape_debug()));
                    }
                }
                continue;
            }
            if k != WILDCARD_TABLE && !is_valid_wire_name(k) {
                faults.push(format!(
                    "[{name}] (not a tool name, an MCP server goes in [mcp.<server>])"
                ));
                continue;
            }
            let (mut perms, is_in_doubt) = ToolPermissions::parse(k, section, faults);
            if is_in_doubt {
                file.in_doubt.insert(ToolKey::native(k));
            }
            if k == WILDCARD_TABLE
                && let Some(default) = perms.default.take()
                && default != DefaultEffect::Allow
            {
                faults.push(format!(
                    "[{name}] default (the one for every tool goes above all sections)"
                ));
            }
            file.tools.insert(k.clone(), perms);
        }
        Ok(file)
    }
}

/// Takes out `deny = false`, empty lists and what is empty without them. They never
/// made a rule, so nobody can think that they forbid something.
fn drop_leftovers(table: &mut toml::Table) {
    table.retain(|key, value| match (key, value) {
        ("allow" | "deny", toml::Value::Boolean(is_on)) => *is_on,
        ("allow" | "deny", toml::Value::Array(items)) => !items.is_empty(),
        // A section here is a wrong value, so it has to stay one.
        ("allow" | "deny" | "default", _) => true,
        (_, toml::Value::Table(section)) => {
            drop_leftovers(section);
            !section.is_empty()
        }
        _ => true,
    });
}

#[derive(Debug, Clone, Default)]
struct ToolPermissions {
    allow: Option<ScopeSet>,
    deny: Option<ScopeSet>,
    default: Option<DefaultEffect>,
}

impl ToolPermissions {
    /// Also says whether the section is [`PermissionsFileConfig::in_doubt`].
    fn parse(tool: &str, section: &toml::Table, faults: &mut Vec<String>) -> (Self, bool) {
        let mut perms = Self::default();
        let mut is_in_doubt = false;
        for (key, value) in section {
            let (is_read, problem) = match key.as_str() {
                "allow" => (ScopeSet::read(value, &mut perms.allow), NOT_PATTERNS),
                "deny" => (ScopeSet::read(value, &mut perms.deny), NOT_PATTERNS),
                "default" => {
                    perms.default = value.clone().try_into().ok();
                    (perms.default.is_some(), NOT_A_DEFAULT)
                }
                _ => {
                    faults.push(format!("[{tool}] {} ({UNKNOWN_KEY})", key.escape_debug()));
                    continue;
                }
            };
            if !is_read {
                is_in_doubt = true;
                faults.push(format!("[{tool}] {key} ({problem}){ONLY_DENIES}"));
            }
        }
        if is_in_doubt {
            perms.allow = None;
            perms.default = perms.default.filter(|it| *it != DefaultEffect::Allow);
        }
        (perms, is_in_doubt)
    }

    fn scopes_mut(&mut self, effect: Effect) -> &mut Option<ScopeSet> {
        match effect {
            Effect::Allow => &mut self.allow,
            Effect::Deny => &mut self.deny,
        }
    }
}

#[derive(Debug, Clone)]
enum ScopeSet {
    All(bool),
    Scopes(Vec<String>),
}

impl ScopeSet {
    /// Puts what can be read of `value` in `scopes`. `false` if there is a mistake in
    /// it. A string is read as one pattern, but `"rm *, sudo *"` was to be two.
    fn read(value: &toml::Value, scopes: &mut Option<Self>) -> bool {
        let (read, is_whole) = match value {
            toml::Value::Boolean(all) => (Self::All(*all), true),
            toml::Value::String(one) => (Self::Scopes(vec![one.clone()]), false),
            toml::Value::Array(items) => {
                let patterns = items.iter().filter_map(toml::Value::as_str);
                let patterns: Vec<_> = patterns.map(str::to_owned).collect();
                let is_whole = patterns.len() == items.len();
                (Self::Scopes(patterns), is_whole)
            }
            _ => return false,
        };
        *scopes = Some(read);
        is_whole
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effect {
    Allow,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DefaultEffect {
    Allow,
    Deny,
    #[default]
    Prompt,
}

impl DefaultEffect {
    fn stricter(self, other: Self) -> Self {
        if self == Self::Deny || other == Self::Allow {
            self
        } else {
            other
        }
    }
}

impl From<Effect> for DefaultEffect {
    fn from(e: Effect) -> Self {
        match e {
            Effect::Allow => DefaultEffect::Allow,
            Effect::Deny => DefaultEffect::Deny,
        }
    }
}

#[derive(Debug, Clone)]
pub enum PermissionTarget {
    Global,
    Project(ProjectConfig),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ToolKey {
    Wildcard,
    Native(Arc<str>),
    McpServer { server: Arc<str> },
    McpTool { server: Arc<str>, tool: Arc<str> },
}

/// NOTE: `ToolKey` deliberately does not implement `serde::Deserialize`.
/// Use `ToolKey::parse(&str)` at deserialization boundaries — it performs
/// validation (wire format, server name, length) that a blanket Deserialize
/// would skip. All current deserialization paths go through `parse`.
impl serde::Serialize for ToolKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// Check if a name matches the LLM wire format: `^[a-zA-Z0-9_-]{1,64}$`.
/// Tool names with dots, over 64 chars, or special characters are rejected.
pub fn is_valid_wire_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl ToolKey {
    /// Parse a qualified tool name into a `ToolKey`.
    ///
    /// Returns `Err` for malformed input (empty names, empty server/tool parts,
    /// tool names that don't match the wire format `^[a-zA-Z0-9_-]{1,64}$`).
    /// Use this at config/dispatch boundaries where input is untrusted.
    pub fn parse(name: &str) -> Result<Self, ToolKeyParseError> {
        if name.is_empty() {
            return Err(ToolKeyParseError::EmptyName);
        }
        if name == "*" {
            return Ok(Self::Wildcard);
        }
        match name.split_once('.') {
            Some(("", _)) | Some((_, "")) => {
                Err(ToolKeyParseError::MalformedParts(name.to_string()))
            }
            Some((server, "*")) => {
                if !is_valid_server_name(server) {
                    return Err(ToolKeyParseError::InvalidServerName(server.to_string()));
                }
                Ok(Self::McpServer {
                    server: server.into(),
                })
            }
            Some((server, tool)) => {
                if !is_valid_server_name(server) {
                    return Err(ToolKeyParseError::InvalidServerName(server.to_string()));
                }
                if !is_valid_wire_name(tool) {
                    return Err(ToolKeyParseError::InvalidToolName(tool.to_string()));
                }
                // Wire format is server__tool — check total length fits LLM API limits
                let wire_len = server.len() + 2 + tool.len();
                if wire_len > 64 {
                    return Err(ToolKeyParseError::WireNameTooLong {
                        server: server.to_string(),
                        tool: tool.to_string(),
                        len: wire_len,
                    });
                }
                Ok(Self::McpTool {
                    server: server.into(),
                    tool: tool.into(),
                })
            }
            None => {
                if !is_valid_wire_name(name) {
                    return Err(ToolKeyParseError::InvalidToolName(name.to_string()));
                }
                Ok(Self::Native(name.into()))
            }
        }
    }

    /// Create a `ToolKey` from a known-valid native tool name.
    ///
    /// # Panics
    ///
    /// Panics if `name` is empty or contains dots. Use `ToolKey::parse` for
    /// untrusted input or MCP tool names.
    pub fn native(name: &str) -> Self {
        match name {
            "*" => Self::Wildcard,
            _ => {
                assert!(!name.is_empty(), "native tool name must not be empty");
                assert!(
                    !name.contains('.'),
                    "native tool name must not contain dots: {name:?} - use ToolKey::parse for MCP tools"
                );
                Self::Native(name.into())
            }
        }
    }

    pub fn is_mcp(&self) -> bool {
        matches!(self, Self::McpServer { .. } | Self::McpTool { .. })
    }
}

impl std::fmt::Display for ToolKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Wildcard => write!(f, "*"),
            Self::Native(name) => write!(f, "{name}"),
            Self::McpServer { server } => write!(f, "{server}.*"),
            Self::McpTool { server, tool } => write!(f, "{server}.{tool}"),
        }
    }
}

/// Error returned when a tool key string fails validation.
#[derive(Debug, thiserror::Error)]
pub enum ToolKeyParseError {
    #[error("tool name is empty")]
    EmptyName,
    #[error("malformed tool key: empty server or tool part in {0:?}")]
    MalformedParts(String),
    #[error("invalid server name {0:?}: must match [a-zA-Z0-9-]{{1,64}}")]
    InvalidServerName(String),
    #[error("invalid tool name {0:?}: must match [a-zA-Z0-9_-]{{1,64}}")]
    InvalidToolName(String),
    #[error("wire name {server}__{tool} is {len} chars, max 64")]
    WireNameTooLong {
        server: String,
        tool: String,
        len: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRule {
    pub tool: ToolKey,
    pub scope: Option<String>,
    pub effect: Effect,
}

/// The file a saved rule lives in, so a viewer edits the one it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleOrigin {
    Global,
    Project,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigRuleView {
    pub rule: PermissionRule,
    pub origin: RuleOrigin,
}

#[derive(Debug, Clone, Default)]
pub struct PermissionsConfig {
    pub default: DefaultEffect,
    pub tool_defaults: HashMap<ToolKey, DefaultEffect>,
    pub rules: Vec<PermissionRule>,
    pub yolo: bool,
    /// What in the permissions files does not count, ready to show. The user has
    /// to hear of it, since a deny in there holds nothing up.
    pub faults: Vec<String>,
    /// Denies may be missing here, since a file or a part of it could not be read.
    pub is_incomplete: bool,
    /// What the rest was built from. Empty unless it came from the files.
    pub layers: PermissionLayers,
}

impl PermissionsConfig {
    /// For a `/reload`, where `old` is what counted until now. A file that cannot be
    /// read does not say that its denies are gone, so they stay. No allow does, as
    /// the user may have removed it.
    pub fn keeping_denies_of(self, old: Self) -> Self {
        if !self.is_incomplete {
            return self;
        }
        let mut defaults = old.layers.defaults();
        defaults
            .entry(None)
            .or_insert((DefaultEffect::Prompt, RuleOrigin::Global));
        let mut layers = self.layers.clone();
        layers.before = Before {
            denies: old.layers.denies(),
            defaults,
        };
        self.rebuilt(layers)
    }

    /// These permissions with what `file` says by now, or why it cannot be read.
    /// The file of a project that nobody vouched for is not read a second time:
    /// the denies hold that the session opened with.
    pub fn reread(&self, file: RuleOrigin, project_config: &ProjectConfig) -> Result<Self, String> {
        self.reread_inner(file, paths::config_dir().ok().as_deref(), project_config)
    }

    fn reread_inner(
        &self,
        file: RuleOrigin,
        global_dir: Option<&Path>,
        project_config: &ProjectConfig,
    ) -> Result<Self, String> {
        let mut layers = self.layers.clone();
        let (layer, path) = match file {
            RuleOrigin::Global => (
                &mut layers.global,
                global_dir.map(|dir| dir.join(PERMISSIONS_FILE)),
            ),
            RuleOrigin::Project => (
                &mut layers.project,
                project_config
                    .gated_path(GatedFile::Permissions)
                    .filter(|_| project_config.still_covers(GatedFile::Permissions)),
            ),
        };
        if let Some(path) = path {
            *layer = read_permissions_strict(&path).map_err(|e| printable(&e))?;
        }
        Ok(self.rebuilt(layers))
    }

    fn rebuilt(&self, layers: PermissionLayers) -> Self {
        Self {
            yolo: self.yolo,
            ..build_permissions(layers)
        }
    }

    /// These permissions with `rules`, which `file` just got. Whatever else it says by
    /// now is not read.
    pub fn with_saved(&self, rules: &[PermissionRule], file: RuleOrigin) -> Self {
        let mut layers = self.layers.clone();
        for rule in rules {
            layers.of(file).add(rule.clone());
        }
        self.rebuilt(layers)
    }

    /// These permissions without a rule that just left its file, which is not read
    /// either.
    pub fn without_saved(&self, gone: &ConfigRuleView) -> Self {
        let mut layers = self.layers.clone();
        layers.remove(gone);
        self.rebuilt(layers)
    }

    /// Every saved rule these permissions have, tagged with the file it came from,
    /// for a viewer that removes the one it shows. An untrusted project contributes
    /// only its denies, exactly as [`load_permissions`] enforces them.
    pub fn rule_views(&self) -> Vec<ConfigRuleView> {
        self.layers.views()
    }

    /// What a tool falls back to that no rule matches, and the file that says so. `None`
    /// is for every tool without one of its own.
    pub fn defaults(&self) -> Defaults {
        self.layers.defaults()
    }

    /// Why `file` was skipped, or what in it does not count.
    pub fn faults_of(&self, file: RuleOrigin) -> &[String] {
        match file {
            RuleOrigin::Global => &self.layers.global.faults,
            RuleOrigin::Project => &self.layers.project.faults,
        }
    }
}

#[derive(Clone)]
pub struct Config {
    pub always_yolo: bool,
    /// Tokens. `None` means no global ceiling.
    pub context_window: Option<u32>,
    pub unattended_asks: UnattendedAsks,
    pub session_defaults: SessionDefaults,
    pub ui: UiConfig,
    pub agent: AgentConfig,
    pub provider: ProviderConfig,
    pub storage: StorageConfig,
    pub net: NetConfig,
    pub trust: TrustConfig,
    pub telemetry: TelemetryConfig,
    pub permissions: PermissionsConfig,
    pub plugins: PluginsConfig,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum ClockFormat {
    #[serde(rename = "12h")]
    Hour12,
    #[serde(rename = "24h")]
    Hour24,
    #[default]
    #[serde(rename = "system")]
    System,
}

#[derive(Debug, Clone, ConfigSection)]
#[config(section = "ui")]
pub struct UiConfig {
    #[config(default = true, desc = "Show splash animation on startup")]
    pub splash_animation: bool,

    #[config(default = true, desc = "Show vertical scrollbar in scrollable areas")]
    pub scrollbar: bool,

    #[config(
        default = true,
        desc = "Render inline images in terminals with graphics support"
    )]
    pub inline_images: bool,

    #[config(
        default = NotificationMethod::Auto,
        ty = "string",
        default_doc = "auto",
        desc = "Notification method: auto, osc9, bell, notify, or off"
    )]
    pub notifications: NotificationMethod,

    #[config(
        default = true,
        desc = "Report session state (idle, working, blocked, done, error) to the terminal with OSC 7501"
    )]
    pub program_status: bool,

    #[config(default = DEFAULT_FLASH_DURATION_MS, desc = "Duration of flash messages (ms)")]
    pub flash_duration_ms: u64,

    #[config(default = DEFAULT_TYPEWRITER_MS_PER_CHAR, desc = "Typewriter effect speed (ms/char)")]
    pub typewriter_ms_per_char: u64,

    #[config(
        default = DEFAULT_MOUSE_SCROLL_LINES,
        min = MIN_MOUSE_SCROLL_LINES,
        default_doc = "1 on macOS, 3 elsewhere",
        desc = "Lines per mouse wheel scroll. Use 1 when your terminal runs on a Mac and Maki runs remotely, e.g. over SSH"
    )]
    pub mouse_scroll_lines: u32,

    #[config(default = DEFAULT_MAX_INPUT_LINES, min = MIN_MAX_INPUT_LINES, desc = "Maximum visible input lines")]
    pub max_input_lines: u32,

    #[config(
        default = ThinkingLines::Tail(DEFAULT_THINKING_LINES),
        ty = "integer",
        default_doc = "3",
        desc = "Collapse model reasoning to its header and last N lines. Click to toggle. 0 shows only the header, -1 never collapses"
    )]
    pub thinking_lines: ThinkingLines,

    #[config(
        default = false,
        desc = "Show your terminal's background instead of the theme's"
    )]
    pub transparent_background: bool,

    #[config(default = ClockFormat::System, ty = "String", default_doc = "system", desc = "Clock format for timestamps: \"12h\", \"24h\", or \"system\" (follow the OS preference, 24h when unknown)")]
    pub clock_format: ClockFormat,

    #[config(skip, default = "None")]
    pub theme: Option<ThemePair>,

    #[config(skip, default = "ToolOutputLines::default()")]
    pub tool_output_lines: ToolOutputLines,
}

impl UiConfig {
    pub fn flash_duration(&self) -> Duration {
        Duration::from_millis(self.flash_duration_ms)
    }

    pub fn from_file(f: UiFileConfig) -> Self {
        Self {
            splash_animation: f.splash_animation.unwrap_or(true),
            scrollbar: f.scrollbar.unwrap_or(true),
            inline_images: f.inline_images.unwrap_or(true),
            notifications: f.notifications.unwrap_or_default(),
            program_status: f.program_status.unwrap_or(true),
            flash_duration_ms: f.flash_duration_ms.unwrap_or(DEFAULT_FLASH_DURATION_MS),
            typewriter_ms_per_char: f
                .typewriter_ms_per_char
                .unwrap_or(DEFAULT_TYPEWRITER_MS_PER_CHAR),
            mouse_scroll_lines: f.mouse_scroll_lines.unwrap_or(DEFAULT_MOUSE_SCROLL_LINES),
            max_input_lines: f.max_input_lines.unwrap_or(DEFAULT_MAX_INPUT_LINES),
            thinking_lines: f
                .thinking_lines
                .unwrap_or(ThinkingLines::Tail(DEFAULT_THINKING_LINES)),
            transparent_background: f.transparent_background.unwrap_or(false),
            clock_format: f.clock_format.unwrap_or_default(),
            theme: f.theme,
            tool_output_lines: ToolOutputLines::from_file(f.tool_output_lines),
        }
    }
}

/// Declares every `ui.tool_output_lines` key once: the file struct, the
/// resolved struct, its defaults and the lookup by field all come from this
/// list.
macro_rules! tool_output_lines {
    ($($field:ident = $default:expr),+ $(,)?) => {
        #[derive(Deserialize, Default, Debug, Merge)]
        #[serde(default, deny_unknown_fields)]
        pub struct ToolOutputLinesFile {
            $(pub $field: Option<usize>,)+
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(default)]
        pub struct ToolOutputLines {
            $(pub $field: usize,)+
        }

        impl ToolOutputLines {
            pub const DEFAULT: Self = Self { $($field: $default),+ };

            pub const FIELD_DEFAULTS: &[(&'static str, usize)] =
                &[$((stringify!($field), Self::DEFAULT.$field)),+];

            fn from_file(f: Option<ToolOutputLinesFile>) -> Self {
                let f = f.unwrap_or_default();
                Self { $($field: f.$field.unwrap_or(Self::DEFAULT.$field)),+ }
            }

            pub fn get(&self, tool: &str) -> usize {
                match Self::field_for(tool) {
                    $(stringify!($field) => self.$field,)+
                    _ => self.other,
                }
            }
        }
    };
}

tool_output_lines! {
    bash = 3,
    code_execution = 3,
    task = 3,
    index = 0,
    grep = 3,
    read = 0,
    write = 5,
    web = 3,
    other = 3,
}

impl ToolOutputLines {
    pub fn field_for(tool: &str) -> &'static str {
        match tool {
            "bash" => "bash",
            "code_execution" => "code_execution",
            "task" => "task",
            "index" => "index",
            "grep" | "glob" => "grep",
            "read" | "list" => "read",
            "memory" => "write",
            tool if FILE_WRITE_TOOLS.contains(&tool) => "write",
            "webfetch" | "websearch" => "web",
            _ => "other",
        }
    }
}

impl Default for ToolOutputLines {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Only Windows reads this, Unix always runs `bash -c`. There is no `Cmd`
/// variant because `cmd` is just a program too, one that wants `/C`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShellPreference {
    #[default]
    #[serde(rename = "auto")]
    Auto,
    #[serde(untagged)]
    Program(PathBuf),
}

#[derive(Debug, Clone, ConfigSection, Serialize)]
#[config(section = "agent")]
pub struct AgentConfig {
    #[config(default = DEFAULT_MAX_OUTPUT_BYTES, min = MIN_OUTPUT_BYTES, desc = "Max bytes of tool output the model sees")]
    pub max_output_bytes: usize,

    #[config(default = DEFAULT_MAX_OUTPUT_LINES, min = MIN_OUTPUT_LINES, desc = "Max lines of tool output the model sees")]
    pub max_output_lines: usize,

    #[config(default = DEFAULT_MAX_CONTINUATION_TURNS, min = MIN_MAX_CONTINUATION_TURNS, desc = "Times in a row Maki asks the model to continue after the output limit cuts its reply")]
    pub max_continuation_turns: u32,

    #[config(default = DEFAULT_MAX_TURN_OUTPUT, min = MIN_MAX_TURN_OUTPUT, desc = "Output tokens requested per turn. A high thinking level can raise it, and the model's own limit caps it")]
    pub max_turn_output: u32,

    #[config(default = DEFAULT_COMPACTION_BUFFER, ty = "u32 | string", default_doc = "20%", desc = "Room kept free in the context window, in tokens or percent. Compaction starts when the conversation reaches it. Capped at half the window")]
    pub compaction_buffer: CompactionBuffer,

    #[config(default = DEFAULT_COMPACTION_KEEP_RECENT, desc = "Tokens of recent messages kept word for word after a compaction summary. 0 keeps none. See [the tradeoff](/docs/context/#keep-the-last-messages)")]
    pub compaction_keep_recent: u32,

    #[config(
        ty = "String",
        default = "None",
        desc = "Extra instructions appended to the compaction summary prompt"
    )]
    pub compaction_instructions: Option<String>,

    #[config(
        ty = "String",
        default = "None",
        desc = "Extra instructions the agent receives after any compaction (e.g. re-read plan.md)"
    )]
    pub post_compaction_instructions: Option<String>,

    #[config(
        default = true,
        desc = "Require re-reading a file that changed on disk before editing it"
    )]
    pub stale_read_check: bool,

    #[config(
        default = true,
        desc = "Rewrite the model's bash commands with [rtk](https://github.com/rtk-ai/rtk) when it is installed"
    )]
    pub rtk: bool,

    #[config(
        default = ShellPreference::Auto,
        ty = "string",
        default_doc = "auto",
        desc = "Shell for string commands on Windows (`jobstart`, UI `!`): `auto` (Git Bash if installed, else `cmd.exe`), `cmd`, or a path to an executable"
    )]
    pub shell: ShellPreference,

    #[config(
        default = ThinkingDisplay::Summarized,
        ty = "string",
        default_doc = "summarized",
        desc = "`summarized` or `updates`. With `updates`, Anthropic models that write [progress updates](https://platform.claude.com/docs/en/build-with-claude/thinking#progress-updates) (Opus and Sonnet 5.5, Fable 5, Mythos 5.1 and later) send short notes between tool calls instead of reasoning summaries. Other models ignore it"
    )]
    pub thinking_display: ThinkingDisplay,

    #[config(skip, default = "None")]
    pub max_turns: Option<u32>,

    /// Dollar cap on a session's total spend, subagents and compaction
    /// included. Checked before each request, so the request that crosses it
    /// finishes and the next one never starts.
    #[config(skip, default = "None")]
    pub max_budget_usd: Option<f64>,

    #[config(skip, default = "Vec::new()")]
    pub allowed_tools: Vec<String>,

    /// Only from the CLI's `--disallowed-tools`. A disabled plugin never
    /// registers its tool, so its name stays free for another plugin to claim.
    #[config(skip, default = "Vec::new()")]
    pub disabled_tools: Vec<String>,

    /// Which instruction files load, and the per-project overrides. Set from
    /// the top-level `instructions` table in `into_config`, not from the
    /// `[agent]` section, because only the global `init.lua` may set them.
    #[config(skip, default = "InstructionsConfig::default()")]
    pub instructions: InstructionsConfig,
}

impl AgentConfig {
    fn from_file(file: AgentFileConfig) -> Self {
        Self {
            max_output_bytes: file.max_output_bytes.unwrap_or(DEFAULT_MAX_OUTPUT_BYTES),
            max_output_lines: file.max_output_lines.unwrap_or(DEFAULT_MAX_OUTPUT_LINES),
            max_continuation_turns: file
                .max_continuation_turns
                .unwrap_or(DEFAULT_MAX_CONTINUATION_TURNS),
            max_turn_output: file.max_turn_output.unwrap_or(DEFAULT_MAX_TURN_OUTPUT),
            compaction_buffer: file.compaction_buffer.unwrap_or(DEFAULT_COMPACTION_BUFFER),
            compaction_keep_recent: file
                .compaction_keep_recent
                .unwrap_or(DEFAULT_COMPACTION_KEEP_RECENT),
            compaction_instructions: file.compaction_instructions,
            post_compaction_instructions: file.post_compaction_instructions,
            stale_read_check: file.stale_read_check.unwrap_or(true),
            rtk: file.rtk.unwrap_or(true),
            shell: file.shell.unwrap_or_default(),
            thinking_display: file.thinking_display.unwrap_or_default(),
            max_turns: None,
            max_budget_usd: None,
            allowed_tools: Vec::new(),
            disabled_tools: Vec::new(),
            instructions: InstructionsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, ConfigSection)]
#[config(section = "provider", fields_only)]
pub struct ProviderConfig {
    #[config(
        ty = "String",
        desc = "Default model identifier (e.g. `anthropic/claude-sonnet-4-6`)"
    )]
    pub default_model: Option<String>,

    #[config(
        ty = "string[]",
        default_doc = "[]",
        desc = "Globs of the `provider/model-id` specs you can use. Empty allows all"
    )]
    pub allowed_models: Vec<String>,

    #[config(
        ty = "string[]",
        default_doc = "[]",
        desc = "Globs of specs to exclude. Wins over `allowed_models`"
    )]
    pub excluded_models: Vec<String>,

    #[config(skip)]
    pub model_policy: ModelPolicy,

    #[config(skip)]
    pub model_defaults: BTreeMap<String, ModelDefaults>,

    #[config(key = "connect_timeout_secs", ty = "u64", default = DEFAULT_CONNECT_TIMEOUT_SECS,
             min = MIN_CONNECT_TIMEOUT_SECS, val = "self.connect_timeout.as_secs()",
             desc = "HTTP connect timeout (seconds)")]
    pub connect_timeout: Duration,

    #[config(key = "low_speed_timeout_secs", ty = "u64", default = DEFAULT_LOW_SPEED_TIMEOUT_SECS,
             min = MIN_LOW_SPEED_TIMEOUT_SECS, val = "self.low_speed_timeout.as_secs()",
             desc = "Give up on a connection that sends no data for this long (seconds)")]
    pub low_speed_timeout: Duration,

    #[config(key = "stream_timeout_secs", ty = "u64", default = DEFAULT_STREAM_TIMEOUT_SECS,
             min = MIN_STREAM_TIMEOUT_SECS, val = "self.stream_timeout.as_secs()",
             desc = "Streaming response timeout (seconds)")]
    pub stream_timeout: Duration,

    #[config(key = "retry_base_ms", ty = "u64", default = DEFAULT_RETRY_BASE_MS,
             min = MIN_RETRY_BASE_MS,
             desc = "Base delay between retries (milliseconds, grows per attempt)")]
    pub retry_base_ms: u64,

    #[config(key = "retry_max_ms", ty = "u64", default = DEFAULT_RETRY_MAX_MS,
             min = MIN_RETRY_MAX_MS,
             desc = "Longest delay between retries, unless the server names its own (milliseconds)")]
    pub retry_max_ms: u64,

    #[config(key = "max_retries", ty = "u32", default = DEFAULT_MAX_RETRIES,
             desc = "Max retries on a failed connection, and on a rate limit without a Retry-After header. 0 never retries either")]
    pub max_retries: u32,

    #[config(key = "max_timeout_retries", ty = "u32", default = DEFAULT_MAX_TIMEOUT_RETRIES,
             desc = "Max retries on stream timeouts")]
    pub max_timeout_retries: u32,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self::from_file(ProviderFileConfig::default()).expect("empty model policy is valid")
    }
}

impl ProviderConfig {
    fn from_file(f: ProviderFileConfig) -> Result<Self, ConfigError> {
        let allowed_models = f.allowed_models.unwrap_or_default();
        let excluded_models = f.excluded_models.unwrap_or_default();
        let model_policy = ModelPolicy::new(&allowed_models, &excluded_models)?;
        let model_defaults = resolve_model_defaults(f.models)?;
        Ok(Self {
            default_model: f.default_model,
            allowed_models,
            excluded_models,
            model_policy,
            model_defaults,
            connect_timeout: Duration::from_secs(
                f.connect_timeout_secs
                    .unwrap_or(DEFAULT_CONNECT_TIMEOUT_SECS),
            ),
            low_speed_timeout: Duration::from_secs(
                f.low_speed_timeout_secs
                    .unwrap_or(DEFAULT_LOW_SPEED_TIMEOUT_SECS),
            ),
            stream_timeout: Duration::from_secs(
                f.stream_timeout_secs.unwrap_or(DEFAULT_STREAM_TIMEOUT_SECS),
            ),
            retry_base_ms: f.retry_base_ms.unwrap_or(DEFAULT_RETRY_BASE_MS),
            retry_max_ms: f.retry_max_ms.unwrap_or(DEFAULT_RETRY_MAX_MS),
            max_retries: f.max_retries.unwrap_or(DEFAULT_MAX_RETRIES),
            max_timeout_retries: f.max_timeout_retries.unwrap_or(DEFAULT_MAX_TIMEOUT_RETRIES),
        })
    }
}

/// A window of `0` states nothing, so it drops the way the top-level
/// `context_window` drops one.
fn resolve_model_defaults(
    models: Option<BTreeMap<String, ModelFileConfig>>,
) -> Result<BTreeMap<String, ModelDefaults>, ConfigError> {
    let mut resolved = BTreeMap::new();
    for (model, entry) in models.unwrap_or_default() {
        let thinking = entry
            .thinking
            .map(AlwaysThinking::resolve)
            .transpose()
            .map_err(|source| ConfigError::ModelThinking {
                model: model.clone(),
                source,
            })?;
        resolved.insert(
            model,
            ModelDefaults {
                thinking,
                context_window: entry.context_window.filter(|window| *window > 0),
            },
        );
    }
    Ok(resolved)
}

#[derive(Debug, Clone)]
pub struct ModelPolicy {
    allowed: GlobSet,
    excluded: GlobSet,
    has_allowed_models: bool,
}

impl Default for ModelPolicy {
    fn default() -> Self {
        Self::allow_all()
    }
}

impl ModelPolicy {
    fn allow_all() -> Self {
        Self::new(&[], &[]).expect("empty model policy is valid")
    }

    pub fn new(allowed_models: &[String], excluded_models: &[String]) -> Result<Self, ConfigError> {
        Ok(Self {
            allowed: Self::compile("allowed_models", allowed_models)?,
            excluded: Self::compile("excluded_models", excluded_models)?,
            has_allowed_models: !allowed_models.is_empty(),
        })
    }

    fn compile(field: &'static str, patterns: &[String]) -> Result<GlobSet, ConfigError> {
        let mut globset = GlobSetBuilder::new();
        for pattern in patterns {
            let glob = GlobBuilder::new(pattern)
                .literal_separator(false)
                .build()
                .map_err(|source| ConfigError::InvalidModelPattern {
                    field,
                    pattern: pattern.clone(),
                    source,
                })?;
            globset.add(glob);
        }
        globset
            .build()
            .map_err(|source| ConfigError::InvalidModelPattern {
                field,
                pattern: String::new(),
                source,
            })
    }

    pub fn is_restrictive(&self) -> bool {
        self.has_allowed_models || !self.excluded.is_empty()
    }

    pub fn allows(&self, spec: &str) -> bool {
        (!self.has_allowed_models || self.allowed.is_match(spec)) && !self.excluded.is_match(spec)
    }
}

#[derive(Debug, Clone, Copy, ConfigSection)]
#[config(section = "storage", fields_only)]
pub struct StorageConfig {
    #[config(key = "max_log_bytes_mb", ty = "u64", default = DEFAULT_MAX_LOG_BYTES_MB,
             min = MIN_MAX_LOG_BYTES_MB, val = "self.max_log_bytes / (1024 * 1024)",
             desc = "Max total log size (MB)")]
    pub max_log_bytes: u64,

    #[config(default = DEFAULT_MAX_LOG_FILES, min = MIN_MAX_LOG_FILES,
             desc = "Max number of log files to keep")]
    pub max_log_files: u32,

    #[config(default = DEFAULT_INPUT_HISTORY_SIZE, min = MIN_INPUT_HISTORY_SIZE,
             desc = "Number of input history entries to retain")]
    pub input_history_size: usize,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self::from_file(StorageFileConfig::default())
    }
}

impl StorageConfig {
    pub fn from_file(f: StorageFileConfig) -> Self {
        Self {
            max_log_bytes: f.max_log_bytes_mb.unwrap_or(DEFAULT_MAX_LOG_BYTES_MB) * 1024 * 1024,
            max_log_files: f.max_log_files.unwrap_or(DEFAULT_MAX_LOG_FILES),
            input_history_size: f.input_history_size.unwrap_or(DEFAULT_INPUT_HISTORY_SIZE),
        }
    }
}

/// Escape hatches for the SSRF guard in `maki.net`, which every HTTP tool
/// goes through. The model picks the URL, so private and metadata addresses
/// are refused unless the user named the host here.
#[derive(Debug, Clone, ConfigSection)]
#[config(section = "net")]
pub struct NetConfig {
    #[config(
        ty = "string[]",
        default = "Vec::new()",
        default_doc = "[]",
        desc = "Hosts allowed to resolve to a private or loopback address, as `host`, `host:port`, or a CIDR range. Plain `http://` is kept for them instead of being upgraded to `https://`"
    )]
    pub allowed_private_hosts: Vec<String>,
}

impl NetConfig {
    fn from_file(f: NetFileConfig) -> Self {
        Self {
            allowed_private_hosts: f.allowed_private_hosts.unwrap_or_default(),
        }
    }
}

/// Compiled `trust.paths`, matched against the canonical project root the
/// trust store keys on. The patterns are kept next to the [`GlobSet`] so a
/// grant can name the one that produced it.
///
/// Reading this from the global `init.lua` adds no power: that file already
/// runs arbitrary Lua in this process. Ask through
/// [`project::policy_grant`](crate::project::policy_grant) so a match is
/// recorded like any other yes.
#[derive(Debug, Clone)]
pub struct TrustConfig {
    matcher: GlobSet,
    patterns: Vec<String>,
    pub prompt: bool,
}

impl Default for TrustConfig {
    fn default() -> Self {
        Self {
            matcher: GlobSet::empty(),
            patterns: Vec::new(),
            prompt: true,
        }
    }
}

impl TrustConfig {
    pub fn from_file(f: TrustFileConfig) -> Result<Self, ConfigError> {
        let patterns = f.paths.unwrap_or_default();
        Ok(Self {
            matcher: Self::compile(&patterns)?,
            patterns,
            prompt: f.prompt.unwrap_or(true),
        })
    }

    /// `literal_separator` is on, unlike [`ModelPolicy`]: a path is segmented,
    /// so `~/src/*` must mean the projects directly under it and `~/src/**`
    /// the whole tree.
    fn compile(patterns: &[String]) -> Result<GlobSet, ConfigError> {
        let mut globset = GlobSetBuilder::new();
        for pattern in patterns {
            let glob = GlobBuilder::new(&expand_home(pattern))
                .literal_separator(true)
                .build()
                .map_err(|source| ConfigError::InvalidTrustPattern {
                    pattern: pattern.clone(),
                    source,
                })?;
            globset.add(glob);
        }
        globset
            .build()
            .map_err(|source| ConfigError::InvalidTrustPattern {
                pattern: String::new(),
                source,
            })
    }

    /// The pattern as the user wrote it, not the expanded form, since it is
    /// what they would search their `init.lua` for.
    pub(crate) fn matched_pattern(&self, root: &Path) -> Option<&str> {
        let matched = *self.matcher.matches(root).first()?;
        self.patterns.get(matched).map(String::as_str)
    }
}

/// Globs are matched against absolute canonical paths, so a leading `~` has to
/// become one. An unknown home leaves the pattern alone, where it simply
/// matches nothing. `~user` is not a home reference and is left alone too.
fn expand_home(pattern: &str) -> String {
    let Some(rest) = pattern
        .strip_prefix('~')
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
    else {
        return pattern.to_owned();
    };
    match paths::home() {
        Some(home) => format!("{}{rest}", home.display()),
        None => pattern.to_owned(),
    }
}

/// Resolved `instructions` config. Carried on [`AgentConfig`] so every
/// instruction load sees the same answer.
#[derive(Debug, Clone, Default, Serialize)]
pub struct InstructionsConfig {
    /// `None` loads the built-in file list.
    pub files: Option<Vec<String>>,
    pub overrides: Vec<ProjectOverride>,
}

impl InstructionsConfig {
    pub fn from_file(file: InstructionsFileConfig) -> Result<Self, ConfigError> {
        let mut resolved = Vec::with_capacity(file.overrides.len());
        for entry in file.overrides {
            resolved.push(ProjectOverride {
                path_matcher: compiled_matcher(entry.path.as_deref(), compile_path_glob)?,
                remote_matcher: compiled_matcher(entry.remote.as_deref(), compile_glob)?,
                path: entry.path,
                remote: entry.remote,
                files: entry.files,
            });
        }
        Ok(Self {
            files: file.files,
            overrides: resolved,
        })
    }

    /// Whether any `overrides` entry matches on `remote`, so the caller knows
    /// it has to read the project's git remotes before resolving.
    pub fn needs_remotes(&self) -> bool {
        self.overrides.iter().any(|entry| entry.remote.is_some())
    }

    /// The file list that applies to the project at `project_root`, whose git
    /// remotes are `remotes`. The first matching `overrides` entry wins;
    /// `default` applies when nothing configured does.
    pub fn resolve_files(
        &self,
        project_root: &Path,
        remotes: &[String],
        default: &[&str],
    ) -> Vec<String> {
        let mut files = self.files.clone();
        for entry in &self.overrides {
            if entry.matches(project_root, remotes) {
                if let Some(entry_files) = &entry.files {
                    files = Some(entry_files.clone());
                }
                break;
            }
        }
        files.unwrap_or_else(|| default.iter().map(|file| file.to_string()).collect())
    }
}

/// One `instructions.overrides` entry, with its matchers precompiled at load.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectOverride {
    pub path: Option<String>,
    pub remote: Option<String>,
    pub files: Option<Vec<String>>,
    #[serde(skip)]
    path_matcher: Option<GlobMatcher>,
    #[serde(skip)]
    remote_matcher: Option<GlobMatcher>,
}

fn compiled_matcher(
    pattern: Option<&str>,
    compile: fn(&str) -> Result<GlobMatcher, globset::Error>,
) -> Result<Option<GlobMatcher>, ConfigError> {
    let Some(pattern) = pattern else {
        return Ok(None);
    };
    compile(pattern)
        .map(Some)
        .map_err(|source| ConfigError::InvalidOverridePattern {
            pattern: pattern.to_owned(),
            source,
        })
}

/// `path` patterns name local directories, so `~` expands like
/// `trust.paths`; `remote` patterns match the normalized URL instead.
fn compile_path_glob(pattern: &str) -> Result<GlobMatcher, globset::Error> {
    compile_glob(&expand_home(pattern))
}

fn compile_glob(pattern: &str) -> Result<GlobMatcher, globset::Error> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
}

impl ProjectOverride {
    /// Both matchers must match when both are set; an entry with neither
    /// matches every project.
    fn matches(&self, project_root: &Path, remotes: &[String]) -> bool {
        if let Some(matcher) = &self.path_matcher
            && !matcher.is_match(project_root)
        {
            return false;
        }
        if let Some(matcher) = &self.remote_matcher
            && !remotes
                .iter()
                .any(|url| matcher.is_match(normalize_remote_url(url)))
        {
            return false;
        }
        true
    }
}

/// A remote URL reduced to `host/path`, so a `remote` glob names the project
/// and not the transport: `https://host/a/b.git`, `ssh://git@host/a/b.git`
/// and `git@host:a/b.git` all become `host/a/b`.
fn normalize_remote_url(url: &str) -> String {
    let mut s = url.trim();
    let has_scheme = s.contains("://");
    if let Some((_, rest)) = s.split_once("://") {
        s = rest;
    }
    // `user@` goes next: `ssh://git@host/...` and scp-like `git@host:...`
    if let Some((user, rest)) = s.split_once('@')
        && !user.contains('/')
        && (has_scheme || !user.contains(':'))
    {
        s = rest;
    }
    let mut normalized = s.trim_end_matches('/').to_owned();
    // What is left is `host/path`, `host:port/path` or scp-like `host:path`.
    // A drive letter (`C:\...`) is a single character, an intranet host may
    // have no dot, so only that one stays alone.
    if let Some((host, rest)) = normalized.split_once(':')
        && host.len() > 1
        && !host.contains('/')
    {
        match rest.split_once('/') {
            // `host:port/path`: the port is dropped
            Some((port, path)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
                normalized = format!("{host}/{path}");
            }
            // scp-like `host:path`
            _ => normalized = format!("{host}/{rest}"),
        }
    }
    if let Some(stripped) = normalized.strip_suffix(".git") {
        normalized = stripped.to_owned();
    }
    normalized
}

/// OpenTelemetry export settings. Every field also has an `OTEL_*` (or
/// `MAKI_*`) environment variable, which wins over what is set here.
///
/// Fields stay optional: `maki-otel` owns the defaults, so the meaning of
/// "unset" is decided in one place.
#[derive(Deserialize, Debug, Clone, ConfigSection, Merge)]
#[serde(default, deny_unknown_fields)]
#[config(section = "telemetry")]
pub struct TelemetryConfig {
    #[config(default = None, ty = "bool", default_doc = "false",
             env = "MAKI_ENABLE_TELEMETRY",
             desc = "Master switch")]
    pub enabled: Option<bool>,

    #[config(default = None, ty = "string", default_doc = "none",
             env = "OTEL_METRICS_EXPORTER",
             desc = "Where metrics go: `otlp`, `console`, `none`, or a comma-separated mix")]
    pub metrics_exporter: Option<String>,

    #[config(default = None, ty = "string", default_doc = "none",
             env = "OTEL_LOGS_EXPORTER",
             desc = "Where events go: `otlp`, `console`, `none`, or a comma-separated mix")]
    pub logs_exporter: Option<String>,

    #[config(default = None, ty = "string", default_doc = "http/json",
             env = "OTEL_EXPORTER_OTLP_PROTOCOL",
             desc = "OTLP protocol: `grpc`, `http/protobuf`, or `http/json`")]
    pub protocol: Option<String>,

    #[config(default = None, ty = "string", default_doc = "http://localhost:4318",
             env = "OTEL_EXPORTER_OTLP_ENDPOINT",
             desc = "Collector endpoint. HTTP appends `/v1/metrics` and `/v1/logs`. The gRPC default is `http://localhost:4317`")]
    pub endpoint: Option<String>,

    #[config(default = None, ty = "table", default_doc = "{}",
             env = "OTEL_EXPORTER_OTLP_HEADERS",
             desc = "Headers sent with every export")]
    pub headers: Option<BTreeMap<String, String>>,

    #[config(default = None, ty = "integer", default_doc = "10000",
             env = "OTEL_EXPORTER_OTLP_TIMEOUT",
             desc = "Deadline for one export, retries included (ms)")]
    pub timeout_ms: Option<u64>,

    #[config(default = None, ty = "string", default_doc = "none",
             env = "OTEL_EXPORTER_OTLP_COMPRESSION",
             desc = "Payload compression: `gzip` or `none`")]
    pub compression: Option<String>,

    #[config(default = None, ty = "string", default_doc = "-",
             env = "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
             desc = "Metrics-only protocol override")]
    pub metrics_protocol: Option<String>,

    #[config(default = None, ty = "string", default_doc = "-",
             env = "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
             desc = "Metrics-only endpoint, used verbatim with no path appended")]
    pub metrics_endpoint: Option<String>,

    #[config(default = None, ty = "table", default_doc = "{}",
             env = "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
             desc = "Metrics-only headers, merged over `headers`")]
    pub metrics_headers: Option<BTreeMap<String, String>>,

    #[config(default = None, ty = "integer", default_doc = "-",
             env = "OTEL_EXPORTER_OTLP_METRICS_TIMEOUT",
             desc = "Metrics-only export deadline (ms)")]
    pub metrics_timeout_ms: Option<u64>,

    #[config(default = None, ty = "string", default_doc = "-",
             env = "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL",
             desc = "Logs-only protocol override")]
    pub logs_protocol: Option<String>,

    #[config(default = None, ty = "string", default_doc = "-",
             env = "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
             desc = "Logs-only endpoint, used verbatim with no path appended")]
    pub logs_endpoint: Option<String>,

    #[config(default = None, ty = "table", default_doc = "{}",
             env = "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
             desc = "Logs-only headers, merged over `headers`")]
    pub logs_headers: Option<BTreeMap<String, String>>,

    #[config(default = None, ty = "integer", default_doc = "-",
             env = "OTEL_EXPORTER_OTLP_LOGS_TIMEOUT",
             desc = "Logs-only export deadline (ms)")]
    pub logs_timeout_ms: Option<u64>,

    #[config(default = None, ty = "integer", default_doc = "60000",
             env = "OTEL_METRIC_EXPORT_INTERVAL",
             desc = "How often metrics are exported (ms)")]
    pub metrics_interval_ms: Option<u64>,

    #[config(default = None, ty = "integer", default_doc = "1000",
             env = "OTEL_LOGS_EXPORT_INTERVAL, OTEL_BLRP_SCHEDULE_DELAY",
             desc = "How often queued events are flushed (ms)")]
    pub logs_interval_ms: Option<u64>,

    #[config(default = None, ty = "integer", default_doc = "2048",
             env = "OTEL_BLRP_MAX_QUEUE_SIZE",
             desc = "Event queue capacity, at most 65536. Events are dropped when it is full")]
    pub logs_max_queue_size: Option<usize>,

    #[config(default = None, ty = "integer", default_doc = "512",
             env = "OTEL_BLRP_MAX_EXPORT_BATCH_SIZE",
             desc = "Maximum events per export request")]
    pub logs_max_export_batch_size: Option<usize>,

    #[config(default = None, ty = "string", default_doc = "delta",
             env = "OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE",
             desc = "Metric temporality: `cumulative`, `delta` or `lowmemory`")]
    pub metrics_temporality: Option<String>,

    #[config(default = None, ty = "string", default_doc = "maki",
             env = "OTEL_SERVICE_NAME",
             desc = "`service.name` on the exported resource")]
    pub service_name: Option<String>,

    #[config(default = None, ty = "table", default_doc = "{}",
             env = "OTEL_RESOURCE_ATTRIBUTES",
             desc = "Extra resource attributes, your place for team or environment labels")]
    pub resource_attributes: Option<BTreeMap<String, String>>,

    #[config(default = None, ty = "bool", default_doc = "true",
             env = "OTEL_METRICS_INCLUDE_SESSION_ID",
             desc = "Attach `session.id` to metrics. Turn off to keep metric cardinality low")]
    pub metrics_include_session_id: Option<bool>,

    #[config(default = None, ty = "bool", default_doc = "false",
             env = "OTEL_METRICS_INCLUDE_VERSION",
             desc = "Attach `app.version` to metrics")]
    pub metrics_include_version: Option<bool>,

    #[config(default = None, ty = "bool", default_doc = "false",
             env = "OTEL_LOG_USER_PROMPTS",
             desc = "Include prompt text in `maki.user_prompt` events. Off by default")]
    pub log_user_prompts: Option<bool>,

    #[config(default = None, ty = "bool", default_doc = "false",
             env = "OTEL_LOG_TOOL_DETAILS",
             desc = "Include tool input in `maki.tool_result` events. Off by default")]
    pub log_tool_details: Option<bool>,

    #[config(default = None, ty = "integer", default_doc = "10240",
             env = "MAKI_OTEL_CONTENT_MAX_LENGTH",
             desc = "Character cap on any logged prompt or tool input")]
    pub content_max_length: Option<usize>,
}

#[derive(Debug, Clone, Default)]
pub struct PluginsConfig {
    pub enabled: bool,
    /// Enabled bundled plugins. Deliberately does not include packages: the
    /// host loads the two from different places, and mixing them here made
    /// `load_builtins` reject every installed package by name.
    pub names: Vec<String>,
    /// Enabled external packages.
    pub packages: Vec<String>,
    /// Per-plugin option tables, without `enabled`. Each plugin validates its
    /// own via `maki.api.register_options` at load time.
    pub opts: HashMap<String, JsonMap<String, JsonValue>>,
}

impl PluginsConfig {
    pub fn from_plugins(plugins: HashMap<String, PluginFileConfig>) -> Self {
        Self::from_plugins_and_packages(plugins, &[])
    }

    /// Installed packages default to enabled like Neovim `start/` packages.
    pub fn from_plugins_and_packages(
        plugins: HashMap<String, PluginFileConfig>,
        packages: &[String],
    ) -> Self {
        let enabled = |name: &String| plugins.get(name).and_then(|t| t.enabled).unwrap_or(true);

        let mut all: Vec<String> = DEFAULT_BUILTINS
            .iter()
            .map(|s| (*s).to_owned())
            .filter(|name| enabled(name))
            .collect();

        let mut enabled_packages: Vec<String> = packages
            .iter()
            .filter(|name| !DEFAULT_BUILTINS.contains(&name.as_str()))
            .filter(|name| enabled(name))
            .cloned()
            .collect();
        enabled_packages.sort();
        enabled_packages.dedup();

        let mut extra: Vec<&String> = plugins
            .iter()
            .filter(|(name, cfg)| {
                !DEFAULT_BUILTINS.contains(&name.as_str())
                    && !packages.contains(name)
                    && cfg.enabled.unwrap_or(false)
            })
            .map(|(name, _)| name)
            .collect();
        extra.sort();
        all.extend(extra.into_iter().cloned());

        let opts = plugins
            .iter()
            .filter(|(_, cfg)| !cfg.opts.is_empty())
            .map(|(name, cfg)| (name.clone(), cfg.opts.clone()))
            .collect();

        Self {
            enabled: true,
            names: all,
            packages: enabled_packages,
            opts,
        }
    }
}

impl Config {
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.ui.validate()?;
        self.agent.validate()?;
        self.provider.validate()?;
        self.storage.validate()?;
        Ok(())
    }
}

fn push_rules(
    rules: &mut Vec<PermissionRule>,
    tools: &HashMap<String, ToolPermissions>,
    effect: Effect,
) {
    for (tool, perms) in tools {
        let scope_set = match effect {
            Effect::Deny => &perms.deny,
            Effect::Allow => &perms.allow,
        };
        let Some(scope_set) = scope_set else {
            continue;
        };
        match scope_set {
            ScopeSet::All(true) => rules.push(PermissionRule {
                tool: ToolKey::native(tool),
                scope: None,
                effect,
            }),
            ScopeSet::Scopes(scopes) => {
                for s in scopes {
                    rules.push(PermissionRule {
                        tool: ToolKey::native(tool),
                        scope: Some(s.clone()),
                        effect,
                    });
                }
            }
            ScopeSet::All(false) => {}
        }
    }
}

pub fn is_valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_SERVER_NAME_LEN
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn push_mcp_tool_rule(
    rules: &mut Vec<PermissionRule>,
    server_name: &str,
    tool_name: &str,
    effect: Effect,
    faults: &mut Vec<String>,
) {
    let qualified = format!("{server_name}.{tool_name}");
    match ToolKey::parse(&qualified) {
        Ok(key) => {
            rules.push(PermissionRule {
                tool: key,
                scope: None,
                effect,
            });
        }
        Err(e) => faults.push(format!(
            "[mcp.{server_name}] {} (one name skipped, {e})",
            effect_key(effect)
        )),
    }
}

/// The table under `key`, made if missing. A new one in an inline table is inline
/// too, since any other kind would be lost when the file is written.
fn child_table<'a>(
    parent: &'a mut toml_edit::Item,
    key: &str,
) -> Result<&'a mut toml_edit::Item, String> {
    let empty = if parent.is_inline_table() {
        toml_edit::value(toml_edit::InlineTable::new())
    } else {
        toml_edit::table()
    };
    let child = parent
        .as_table_like_mut()
        .map(|table| table.entry(key).or_insert(empty));
    child
        .filter(|child| child.is_table_like())
        .ok_or_else(|| format!("[{key}] is not a table"))
}

fn push_unique(table: &mut toml_edit::Item, key: &str, value: &str) -> Result<(), String> {
    let scopes = table[key].or_insert(toml_edit::value(toml_edit::Array::new()));
    // One tool of a server needs no list, and now there are two.
    if let Some(value) = scopes.as_value_mut()
        && let Some(one) = value.as_str()
    {
        let mut list = toml_edit::Array::from_iter([one]);
        *list.decor_mut() = value.decor().clone();
        *value = list.into();
    }
    let arr = scopes
        .as_array_mut()
        .ok_or_else(|| format!("{key} is not an array"))?;
    if !arr.iter().any(|v| v.as_str() == Some(value)) {
        arr.push(value);
        arr.set_trailing("\n");
        arr.set_trailing_comma(true);
        for item in arr.iter_mut() {
            item.decor_mut().set_prefix("\n    ");
        }
    }
    Ok(())
}

/// Says whether the section is [`PermissionsFileConfig::in_doubt`]. One string for
/// the name of one tool is no mistake here, and an invalid name is only skipped.
fn parse_mcp_server_table(
    server_name: &str,
    table: &toml::Table,
    rules: &mut Vec<PermissionRule>,
    mcp_defaults: &mut HashMap<ToolKey, DefaultEffect>,
    faults: &mut Vec<String>,
) -> bool {
    if !is_valid_server_name(server_name) {
        faults.push(format!(
            "[mcp.{}] (a server name has only letters, digits and hyphens)",
            server_name.escape_debug()
        ));
        return false;
    }

    let first_rule = rules.len();
    let mut wrong = Vec::new();
    for (key, value) in table {
        match key.as_str() {
            "allow" | "deny" => {
                let effect = if key == "allow" {
                    Effect::Allow
                } else {
                    Effect::Deny
                };
                match value {
                    toml::Value::Array(arr) => {
                        for item in arr {
                            if let Some(tool_name) = item.as_str() {
                                if tool_name == "*" {
                                    // `allow = ["*"]` / `deny = ["*"]` means server-wide.
                                    // Create an McpServer rule so deny-wins logic applies:
                                    // McpServer deny blocks all tools on the server.
                                    // No allow can override a deny — any deny wins.
                                    rules.push(PermissionRule {
                                        tool: ToolKey::McpServer {
                                            server: server_name.into(),
                                        },
                                        scope: None,
                                        effect,
                                    });
                                    continue;
                                }
                                push_mcp_tool_rule(rules, server_name, tool_name, effect, faults);
                            } else {
                                wrong.push((key, NOT_MCP_TOOLS));
                            }
                        }
                    }
                    toml::Value::String(s) => {
                        let tool_name = s.as_str();
                        if tool_name == "*" {
                            // Treat `allow = "*"` the same as `allow = ["*"]` —
                            // create a hard McpServer rule, not a default.
                            rules.push(PermissionRule {
                                tool: ToolKey::McpServer {
                                    server: server_name.into(),
                                },
                                scope: None,
                                effect,
                            });
                        } else {
                            tracing::info!(
                                server = server_name,
                                tool = tool_name,
                                "{key} = \"{tool_name}\" coerced to {key} = [\"{tool_name}\"]: \
                                 consider using array syntax"
                            );
                            push_mcp_tool_rule(rules, server_name, tool_name, effect, faults);
                        }
                    }
                    _ => wrong.push((key, NOT_MCP_TOOLS)),
                }
            }
            "default" => {
                if let Ok(d) = value.clone().try_into::<DefaultEffect>() {
                    mcp_defaults.insert(
                        ToolKey::McpServer {
                            server: server_name.into(),
                        },
                        d,
                    );
                } else {
                    wrong.push((key, NOT_A_DEFAULT));
                }
            }
            other => {
                faults.push(format!(
                    "[mcp.{server_name}] {} ({UNKNOWN_KEY})",
                    other.escape_debug()
                ));
            }
        }
    }
    let is_in_doubt = !wrong.is_empty();
    for (key, problem) in wrong {
        faults.push(format!(
            "[mcp.{server_name}] {key} ({problem}){ONLY_DENIES}"
        ));
    }
    if is_in_doubt {
        let read = rules.split_off(first_rule);
        rules.extend(read.into_iter().filter(|rule| rule.effect == Effect::Deny));
        let server = ToolKey::McpServer {
            server: server_name.into(),
        };
        mcp_defaults.retain(|key, default| *key != server || *default != DefaultEffect::Allow);
    }
    is_in_doubt
}

fn push_mcp_rules(rules: &mut Vec<PermissionRule>, mcp_rules: &[PermissionRule]) {
    for effect in [Effect::Deny, Effect::Allow] {
        rules.extend(
            mcp_rules
                .iter()
                .filter(|rule| rule.effect == effect)
                .cloned(),
        );
    }
}

fn build_permissions(layers: PermissionLayers) -> PermissionsConfig {
    let mut default = DefaultEffect::Prompt;
    let mut tool_defaults = HashMap::new();
    for (tool, (effect, _)) in layers.defaults() {
        match tool {
            Some(tool) => {
                tool_defaults.insert(tool, effect);
            }
            None => default = effect,
        }
    }

    let PermissionLayers {
        global,
        project,
        before,
    } = &layers;
    let mut rules = Vec::new();
    push_mcp_rules(&mut rules, &global.mcp_rules);
    for tools in [&global.tools, &project.tools] {
        push_rules(&mut rules, tools, Effect::Deny);
        push_rules(&mut rules, tools, Effect::Allow);
    }
    push_mcp_rules(&mut rules, &project.mcp_rules);
    for ConfigRuleView { rule, .. } in &before.denies {
        if !rules.contains(rule) {
            rules.push(rule.clone());
        }
    }
    // One that is skipped comes first, since a dialog may have no room for the last.
    let mut files = [global, project];
    files.sort_by_key(|file| !file.is_skipped);
    let faults = files.iter().flat_map(|file| file.faults.clone()).collect();
    PermissionsConfig {
        default,
        tool_defaults,
        rules,
        yolo: false,
        faults,
        is_incomplete: global.is_skipped || project.is_skipped,
        layers,
    }
}

pub fn load_env_files(project_config: &ProjectConfig) {
    load_env_files_with_global(paths::find_config_path(ENV_FILE).as_deref(), project_config);
}

fn load_env_files_with_global(global_env: Option<&Path>, project_config: &ProjectConfig) {
    let mut vars = HashMap::new();
    if let Some(path) = global_env {
        collect_env_vars(path, &mut vars);
    }
    if let Some(path) = project_config.gated_path(GatedFile::Env) {
        collect_env_vars(&path, &mut vars);
    }

    for (key, value) in vars {
        if std::env::var_os(&key).is_none() {
            // SAFETY: single-threaded at startup, before any async runtime
            unsafe { std::env::set_var(&key, &value) };
        }
    }
}

fn collect_env_vars(path: &Path, vars: &mut HashMap<String, String>) {
    let Ok(iter) = dotenvy::from_path_iter(path) else {
        return;
    };
    for item in iter.flatten() {
        vars.insert(item.0, item.1);
    }
}

pub fn load_permissions(project_config: &ProjectConfig) -> PermissionsConfig {
    load_permissions_inner(paths::config_dir().ok().as_deref(), project_config)
}

/// What a tool falls back to, and the file that says so. `None` is for every tool
/// without one of its own.
pub type Defaults = HashMap<Option<ToolKey>, (DefaultEffect, RuleOrigin)>;

/// Both permissions files as they will be enforced. The only reader of them,
/// so anything that lists rules cannot drift from what the manager applies.
#[derive(Debug, Clone, Default)]
pub struct PermissionLayers {
    global: PermissionsFileConfig,
    project: PermissionsFileConfig,
    before: Before,
}

/// What held until a `/reload` that could not read each file, see
/// [`PermissionsConfig::keeping_denies_of`]. It only makes things stricter.
#[derive(Debug, Clone, Default)]
struct Before {
    denies: Vec<ConfigRuleView>,
    defaults: Defaults,
}

impl PermissionLayers {
    fn of(&mut self, file: RuleOrigin) -> &mut PermissionsFileConfig {
        match file {
            RuleOrigin::Global => &mut self.global,
            RuleOrigin::Project => &mut self.project,
        }
    }

    fn files(&self) -> [(&PermissionsFileConfig, RuleOrigin); 2] {
        [
            (&self.global, RuleOrigin::Global),
            (&self.project, RuleOrigin::Project),
        ]
    }

    fn remove(&mut self, gone: &ConfigRuleView) {
        let ConfigRuleView { rule, origin } = gone;
        self.of(*origin).remove(rule);
        self.before.denies.retain(|deny| deny != gone);
        // The default of a server is listed as a rule of it.
        let default = (DefaultEffect::from(rule.effect), *origin);
        self.before
            .defaults
            .retain(|tool, was| tool.as_ref() != Some(&rule.tool) || *was != default);
    }

    fn views(&self) -> Vec<ConfigRuleView> {
        let mut views = Vec::new();
        for (file, origin) in self.files() {
            push_file_views(&mut views, origin, file);
        }
        push_new(&mut views, self.before.denies.iter().cloned());
        let defaults = self.before.defaults.iter();
        let servers = defaults.filter_map(|(tool, (effect, origin))| match (tool, effect) {
            (Some(tool @ ToolKey::McpServer { .. }), DefaultEffect::Deny) => Some(ConfigRuleView {
                rule: PermissionRule {
                    tool: tool.clone(),
                    scope: None,
                    effect: Effect::Deny,
                },
                origin: *origin,
            }),
            _ => None,
        });
        push_new(&mut views, servers);
        views
    }

    /// The deny rules that count, without the defaults of servers.
    fn denies(&self) -> Vec<ConfigRuleView> {
        let mut denies = self.before.denies.clone();
        for (file, origin) in self.files() {
            let rules = file.rules().into_iter();
            let rules = rules.filter(|rule| rule.effect == Effect::Deny);
            push_new(
                &mut denies,
                rules.map(|rule| ConfigRuleView { rule, origin }),
            );
        }
        denies
    }

    /// See [`PermissionsConfig::defaults`]. The project wins, but it may not widen one,
    /// so an `allow` of it does not count. One of a section in doubt may not widen what
    /// would count without it either.
    fn defaults(&self) -> Defaults {
        let counts = |(effect, origin): (DefaultEffect, RuleOrigin)| {
            origin == RuleOrigin::Global || effect != DefaultEffect::Allow
        };
        let every = self.files().into_iter().rev().find_map(|(file, origin)| {
            let default = (file.default?, origin);
            counts(default).then_some(default)
        });
        let mut defaults: Defaults = every.map(|default| (None, default)).into_iter().collect();
        for (file, origin) in self.files() {
            let tools = file.tools.iter();
            let tools =
                tools.filter_map(|(tool, perms)| Some((ToolKey::native(tool), perms.default?)));
            let servers = file.mcp_defaults.iter();
            let servers = servers.map(|(server, effect)| (server.clone(), *effect));
            for (tool, effect) in tools.chain(servers) {
                let mut default = (effect, origin);
                if !counts(default) {
                    continue;
                }
                let is_in_doubt = file.in_doubt.contains(&tool);
                let tool = Some(tool);
                if is_in_doubt && let Some(other) = defaults.get(&tool).copied().or(every) {
                    default = stricter(other, default);
                }
                defaults.insert(tool, default);
            }
        }
        for (tool, was) in &self.before.defaults {
            let now = defaults.get(tool).copied().or(every);
            let now = now.unwrap_or((DefaultEffect::Prompt, was.1));
            defaults.insert(tool.clone(), stricter(now, *was));
        }
        defaults
    }
}

/// Keeps the file with the default that counts.
fn stricter(
    one: (DefaultEffect, RuleOrigin),
    other: (DefaultEffect, RuleOrigin),
) -> (DefaultEffect, RuleOrigin) {
    if one.0.stricter(other.0) == one.0 {
        one
    } else {
        other
    }
}

fn push_new(views: &mut Vec<ConfigRuleView>, more: impl Iterator<Item = ConfigRuleView>) {
    for view in more {
        if !views.contains(&view) {
            views.push(view);
        }
    }
}

/// It quotes a file, and a repository may put terminal codes in its own.
fn printable(fault: &str) -> String {
    let is_code = |c: char| c.is_control() && c != '\n';
    let mut fault = fault.trim_end().replace(is_code, " ");
    if let Some((end, _)) = fault.char_indices().nth(MAX_FAULT_CHARS) {
        fault.truncate(end);
        fault.push('…');
    }
    fault
}

/// A file that cannot be read has no rule, but says why.
fn read_layer(path: &Path) -> PermissionsFileConfig {
    read_permissions_strict(path).unwrap_or_else(|e| PermissionsFileConfig {
        faults: vec![printable(&format!("{FILE_SKIPPED}: {e}"))],
        is_skipped: true,
        ..PermissionsFileConfig::default()
    })
}

fn read_permission_layers(
    global_dir: Option<&Path>,
    project_config: &ProjectConfig,
) -> PermissionLayers {
    let global = global_dir.map(|dir| read_layer(&dir.join(PERMISSIONS_FILE)));

    // The one deliberate exception to the gate: read at any trust level so a
    // repository can narrow the agent inside it, then stripped down to its deny
    // scopes when nobody vouched for the folder.
    let mut project = read_layer(&project_config.project_file(GatedFile::Permissions));
    if !project_config.is_trusted() {
        project.restrict_to_deny_scopes();
    }
    PermissionLayers {
        global: global.unwrap_or_default(),
        project,
        before: Before::default(),
    }
}

fn load_permissions_inner(
    global_dir: Option<&Path>,
    project_config: &ProjectConfig,
) -> PermissionsConfig {
    let permissions = build_permissions(read_permission_layers(global_dir, project_config));
    for fault in &permissions.faults {
        warn!(%fault, "failed to load permissions");
    }
    permissions
}

fn push_file_views(
    views: &mut Vec<ConfigRuleView>,
    origin: RuleOrigin,
    perms: &PermissionsFileConfig,
) {
    let mut rules = perms.rules();
    for (tool, default) in &perms.mcp_defaults {
        let effect = match default {
            DefaultEffect::Allow => Effect::Allow,
            DefaultEffect::Deny => Effect::Deny,
            DefaultEffect::Prompt => continue,
        };
        // A project may not widen a default, so `build_permissions` ignores a
        // project `default = "allow"` and the viewer must not promise it.
        if origin == RuleOrigin::Project && effect == Effect::Allow {
            continue;
        }
        rules.push(PermissionRule {
            tool: tool.clone(),
            scope: None,
            effect,
        });
    }
    views.extend(
        rules
            .into_iter()
            .map(|rule| ConfigRuleView { rule, origin }),
    );
}

fn read_permissions_strict(path: &Path) -> Result<PermissionsFileConfig, String> {
    let content = read_permissions_file(path)?.unwrap_or_default();
    let mut file: PermissionsFileConfig =
        toml::from_str(&content).map_err(|e| format!("failed to parse {}: {e}", path.display()))?;
    for fault in &mut file.faults {
        *fault = printable(&format!("{MISTAKE_IN} {}: {fault}", path.display()));
    }
    Ok(file)
}

/// `None` when there is no such file. A link to nowhere is an error, since the
/// disk with its file may only be away.
fn read_permissions_file(path: &Path) -> Result<Option<String>, String> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == ErrorKind::NotFound && !path.is_symlink() => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// `None` when there is no such file. Any other that cannot be read is an error,
/// or a write would replace the rules in it.
fn read_permissions_doc(path: &Path) -> Result<Option<toml_edit::DocumentMut>, String> {
    let parse = |content: String| {
        content.parse().map_err(|e: toml_edit::TomlError| {
            format!("failed to parse {}: {}", path.display(), e.message())
        })
    };
    read_permissions_file(path)?.map(parse).transpose()
}

/// For whoever is about to change the section of `tool`. If the change took the
/// mistake out of it, what the section allows would count without a word.
fn refuse_in_doubt(
    path: &Path,
    doc: &toml_edit::DocumentMut,
    tool: &ToolKey,
) -> Result<(), String> {
    let section = match tool {
        ToolKey::McpTool { server, .. } => ToolKey::McpServer {
            server: Arc::clone(server),
        },
        other => other.clone(),
    };
    let file: PermissionsFileConfig = toml::from_str(&doc.to_string())
        .map_err(|e| format!("failed to parse {}: {}", path.display(), e.message()))?;
    if file.in_doubt.contains(&section) {
        return Err(format!(
            "cannot change {}: the section of {section} {SECTION_IN_DOUBT}",
            path.display()
        ));
    }
    Ok(())
}

fn write_permissions_doc(path: &Path, doc: &toml_edit::DocumentMut) -> Result<(), String> {
    maki_storage::atomic_write(path, doc.to_string().as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))
}

pub fn global_config_dir() -> Option<PathBuf> {
    paths::config_dir().ok()
}

/// Saves all of `rules` or none. `then` runs once they are in the file and ahead of the
/// next change to it, so what a process goes by can change in step.
pub fn append_permission_rules(
    rules: &[PermissionRule],
    target: &PermissionTarget,
    then: impl FnOnce(),
) -> Result<(), String> {
    let append = || append_permission_rules_with_global(rules, target, paths::config_dir().ok());
    change_permission_files(append, then)
}

/// Nobody else changes a permissions file until `then` ran, or a rule that is saved and
/// removed at once could be gone from the file and still count in the process.
fn change_permission_files<T>(
    change: impl FnOnce() -> Result<T, String>,
    then: impl FnOnce(),
) -> Result<T, String> {
    let _alone = lock_permission_files()?;
    let _write = PERMISSION_WRITE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let changed = change()?;
    then();
    Ok(changed)
}

/// Taken ahead of the read, so nothing another process writes meanwhile is
/// replaced by an older copy. `None` where no lock can be made, as on some
/// network disks, since the file can still be written there.
fn lock_permission_files() -> Result<Option<Lock>, String> {
    let Ok(state) = StateDir::resolve() else {
        return Ok(None);
    };
    let path = state.path().join(PERMISSION_LOCK);
    let mut tries = iter::repeat_with(|| Lock::acquire_retrying(&path)).take(PERMISSION_LOCK_TRIES);
    let settled = tries.find(|tried| !matches!(tried, Err(LockError::Held { .. })));
    match settled {
        Some(Ok(lock)) => Ok(Some(lock)),
        Some(Err(e)) => {
            warn!(error = %e, "changing a permissions file without a lock");
            Ok(None)
        }
        None => Err(format!("{PERMISSION_FILES_BUSY}: {}", path.display())),
    }
}

fn append_permission_rules_with_global(
    rules: &[PermissionRule],
    target: &PermissionTarget,
    global: Option<PathBuf>,
) -> Result<(), String> {
    let path = target_file(target, global)?;
    let existing = read_permissions_doc(&path)?;
    let is_new = existing.is_none();
    let mut doc = existing.unwrap_or_default();
    for rule in rules {
        refuse_in_doubt(&path, &doc, &rule.tool)?;
        insert_permission_entry(&mut doc, &rule.tool, rule.scope.as_deref(), rule.effect)
            .map_err(|e| format!("cannot change {}: {e}", path.display()))?;
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    write_permissions_doc(&path, &doc)?;
    if is_new && let PermissionTarget::Project(project_config) = target {
        project::record_written_file(project_config, PERMISSIONS_FILE);
    }
    Ok(())
}

/// Declining to trust a repository must not leave Maki editing files in it, and
/// an allow rule saved there would be stripped again on the next start.
fn target_file(target: &PermissionTarget, global: Option<PathBuf>) -> Result<PathBuf, String> {
    match target {
        PermissionTarget::Global => global
            .map(|dir| dir.join(PERMISSIONS_FILE))
            .ok_or_else(|| "cannot determine config directory".to_string()),
        PermissionTarget::Project(project_config) => project_config
            .gated_path(GatedFile::Permissions)
            .ok_or_else(|| UNTRUSTED_PROJECT_WRITE.to_string()),
    }
}

fn insert_permission_entry(
    doc: &mut toml_edit::DocumentMut,
    tool_key: &ToolKey,
    scope: Option<&str>,
    effect: Effect,
) -> Result<(), String> {
    let key = effect_key(effect);

    match tool_key {
        // MCP scopes are always wildcarded, so `scope` is ignored for MCP keys.
        ToolKey::McpTool { server, tool } => {
            let server_table = child_table(child_table(doc.as_item_mut(), MCP_TABLE)?, server)?;
            push_unique(server_table, key, tool)?;
        }
        ToolKey::McpServer { server } => {
            let server_table = child_table(child_table(doc.as_item_mut(), MCP_TABLE)?, server)?;
            server_table[DEFAULT_KEY] = toml_edit::value(key);
        }
        ToolKey::Wildcard => {
            // Wildcard rules are config-only; runtime never writes them.
            return Err("cannot write wildcard permission rule to config".to_string());
        }
        ToolKey::Native(name) => {
            let tool_table = child_table(doc.as_item_mut(), name)?;
            match scope {
                Some(s) => push_unique(tool_table, key, s)?,
                None => {
                    tool_table[key] = toml_edit::value(true);
                }
            }
        }
    }
    Ok(())
}

fn effect_key(effect: Effect) -> &'static str {
    match effect {
        Effect::Allow => "allow",
        Effect::Deny => "deny",
    }
}

/// Removes one saved rule from its permissions file. `Ok(false)` means nothing
/// matched, so a stale view does not rewrite the file for nothing. `then` runs all
/// the same, as in [`append_permission_rules`].
pub fn remove_permission_rule(
    tool: &ToolKey,
    scope: Option<&str>,
    effect: Effect,
    target: &PermissionTarget,
    then: impl FnOnce(),
) -> Result<bool, String> {
    let dir = paths::config_dir().ok();
    let remove = || remove_permission_rule_with_global(tool, scope, effect, target, dir);
    change_permission_files(remove, then)
}

fn remove_permission_rule_with_global(
    tool: &ToolKey,
    scope: Option<&str>,
    effect: Effect,
    target: &PermissionTarget,
    global: Option<PathBuf>,
) -> Result<bool, String> {
    let path = target_file(target, global)?;
    let Some(mut doc) = read_permissions_doc(&path)? else {
        return Ok(false);
    };
    refuse_in_doubt(&path, &doc, tool)?;
    if !remove_permission_entry(&mut doc, tool, scope, effect)? {
        return Ok(false);
    }
    write_permissions_doc(&path, &doc)?;
    Ok(true)
}

fn remove_permission_entry(
    doc: &mut toml_edit::DocumentMut,
    tool_key: &ToolKey,
    scope: Option<&str>,
    effect: Effect,
) -> Result<bool, String> {
    let key = effect_key(effect);
    match tool_key {
        ToolKey::McpTool { server, tool } => {
            let Some(server_table) = mcp_server_table(doc, server) else {
                return Ok(false);
            };
            remove_scope_entry(server_table, key, tool)
        }
        // Saved server rules use the `default` key, while a hand-written file
        // may spell one as `allow = ["*"]`. Clear both spellings.
        ToolKey::McpServer { server } => {
            let Some(server_table) = mcp_server_table(doc, server) else {
                return Ok(false);
            };
            let mut removed = false;
            if server_table
                .get(DEFAULT_KEY)
                .and_then(toml_edit::Item::as_str)
                == Some(key)
            {
                server_table.remove(DEFAULT_KEY);
                removed = true;
            }
            removed |= remove_scope_entry(server_table, key, WILDCARD_TABLE)?;
            Ok(removed)
        }
        // A wildcard rule is never written by the runtime, but a hand-written
        // `["*"]` table holds scope rules like any other tool.
        ToolKey::Wildcard => remove_tool_entry(doc, WILDCARD_TABLE, scope, key),
        ToolKey::Native(name) => remove_tool_entry(doc, name, scope, key),
    }
}

fn remove_tool_entry(
    doc: &mut toml_edit::DocumentMut,
    name: &str,
    scope: Option<&str>,
    key: &str,
) -> Result<bool, String> {
    let Some(tool_table) = doc
        .as_table_mut()
        .get_mut(name)
        .and_then(toml_edit::Item::as_table_like_mut)
    else {
        return Ok(false);
    };
    match scope {
        Some(scope) => remove_scope_entry(tool_table, key, scope),
        None => Ok(remove_blanket(tool_table, key)),
    }
}

/// `key` may hold a list by now, whose rules nobody asked to remove.
fn remove_blanket(table: &mut dyn toml_edit::TableLike, key: &str) -> bool {
    let is_blanket = table.get(key).and_then(toml_edit::Item::as_bool) == Some(true);
    is_blanket && table.remove(key).is_some()
}

fn mcp_server_table<'a>(
    doc: &'a mut toml_edit::DocumentMut,
    server: &str,
) -> Option<&'a mut dyn toml_edit::TableLike> {
    doc.as_table_mut()
        .get_mut(MCP_TABLE)?
        .as_table_like_mut()?
        .get_mut(server)?
        .as_table_like_mut()
}

fn remove_scope_entry(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    value: &str,
) -> Result<bool, String> {
    let mut removed = false;
    let mut empty = false;
    if let Some(item) = table.get_mut(key) {
        if let Some(array) = item.as_array_mut() {
            let before = array.len();
            array.retain(|entry| entry.as_str() != Some(value));
            removed = array.len() != before;
            empty = array.is_empty();
        } else if item.as_str() == Some(value) {
            removed = true;
            empty = true;
        }
    }
    if empty {
        table.remove(key);
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{TrustMode, TrustQuestion};
    use maki_storage::sessions::Effort;
    use maki_storage::trusted_folders::{CanonicalFolder, TrustDecision, TrustedFolders};
    use std::cell::Cell;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use std::slice::from_ref;
    use std::sync::MutexGuard;
    use std::thread;
    use tempfile::TempDir;
    use test_case::test_case;

    const GLOBAL_ALLOWED_HOST: &str = "ollama.lan";
    const PROJECT_ALLOWED_HOST: &str = "searx.lan:8888";
    const HOME_GLOB: &str = "~/src/me/*";
    const HOME_TREE_GLOB: &str = "~/src/me/**";
    const BLANKET_GLOB: &str = "**";
    const ABSOLUTE_PATH: &str = "/workspace";
    const BROKEN_GLOB: &str = "[";
    const EXAMPLE_HOST: &str = "example.com";
    const PINNED_PORT: u16 = 7777;
    const OTHER_PORT: u16 = 8443;
    const SEED_SPEC: &str = "test/seed-model";
    const SEED_LEAVES_THE_PICK: &str = "a level the user picked beats what a config file states";
    const MODEL_KEY_IN_ERROR: &str = "anthropic/claude-opus-4-5";
    /// The model defaults table is process global, so the tests that install
    /// one hold this for the length of their assertions.
    static MODEL_DEFAULTS_LOCK: Mutex<()> = Mutex::new(());

    fn install_models(models: &[(&str, ModelDefaults)]) -> MutexGuard<'static, ()> {
        let guard = MODEL_DEFAULTS_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        install_model_settings(
            None,
            models
                .iter()
                .map(|(key, defaults)| ((*key).to_owned(), defaults.clone()))
                .collect(),
        );
        guard
    }

    fn model_defaults(thinking: Option<StoredThinking>) -> ModelDefaults {
        ModelDefaults {
            thinking,
            context_window: None,
        }
    }

    /// `--trust`, the grant that reads and writes no state directory.
    fn session_trusted(root: &Path) -> ProjectConfig {
        project::resolve_noninteractive(root, TrustMode::Session).project_config
    }

    fn append_permission_rule_with_global(
        tool: &ToolKey,
        scope: Option<&str>,
        effect: Effect,
        target: &PermissionTarget,
        global: Option<PathBuf>,
    ) -> Result<(), String> {
        let rule = PermissionRule {
            tool: tool.clone(),
            scope: scope.map(str::to_owned),
            effect,
        };
        append_permission_rules_with_global(&[rule], target, global)
    }

    #[test_case(EXAMPLE_HOST, EXAMPLE_HOST, true ; "exact")]
    #[test_case("api.example.com", EXAMPLE_HOST, false ; "exact_rejects_subdomain")]
    #[test_case("api.example.com", "*.example.com", true ; "wildcard_subdomain")]
    #[test_case("a.b.example.com", "*.example.com", true ; "wildcard_nested_subdomain")]
    #[test_case(EXAMPLE_HOST, "*.example.com", false ; "wildcard_excludes_the_bare_domain")]
    #[test_case("evilexample.com", "*.example.com", false ; "wildcard_needs_a_label_boundary")]
    #[test_case("evilexample.com", EXAMPLE_HOST, false ; "near_miss")]
    // A `*.` with nothing after it used to strip an empty suffix off every
    // host, leaving "does it end in a dot" -- which any name written as an
    // fqdn does, and dns resolves the same either way.
    #[test_case("evil.test.", "*.", false ; "the_empty_wildcard_grants_nothing")]
    #[test_case(EXAMPLE_HOST, "*.", false ; "and_grants_nothing_to_a_bare_name_either")]
    #[test_case("example.com.", EXAMPLE_HOST, true ; "the_root_label_is_the_same_name")]
    #[test_case("api.example.com.", "*.example.com", true ; "including_under_a_wildcard")]
    #[test_case(EXAMPLE_HOST, "example.com.", true ; "however_the_pattern_spells_it")]
    fn host_allowed_patterns(host: &str, pattern: &str, expected: bool) {
        assert_eq!(
            host_allowed(host, PINNED_PORT, &[pattern.to_string()]),
            expected
        );
    }

    #[test_case(EXAMPLE_HOST, OTHER_PORT, EXAMPLE_HOST, true ; "no_port_takes_any_port")]
    #[test_case(EXAMPLE_HOST, PINNED_PORT, "example.com:7777", true ; "a_port_takes_that_port")]
    #[test_case(EXAMPLE_HOST, OTHER_PORT, "example.com:7777", false ; "and_no_other")]
    #[test_case("api.example.com", PINNED_PORT, "*.example.com:7777", true ; "wildcard_with_a_port")]
    #[test_case("::1", PINNED_PORT, "[::1]:7777", true ; "bracketed_ipv6_with_a_port")]
    #[test_case("[::1]", PINNED_PORT, "[::1]:7777", true ; "a_url_spelled_ipv6_host")]
    #[test_case("::1", OTHER_PORT, "::1", true ; "bare_ipv6_takes_any_port")]
    #[test_case("::1", OTHER_PORT, "[::1]", true ; "bracketed_ipv6_without_a_port_takes_any_port")]
    #[test_case(EXAMPLE_HOST, PINNED_PORT, "example.com:", false ; "an_empty_port_grants_nothing")]
    fn host_allowed_ports(host: &str, port: u16, pattern: &str, expected: bool) {
        assert_eq!(host_allowed(host, port, &[pattern.to_string()]), expected);
    }

    #[test_case(EXAMPLE_HOST, true ; "a_host")]
    #[test_case("*.example.com:7777", true ; "a_wildcard_with_a_port")]
    #[test_case("example.com:x", false ; "a_port_that_is_not_a_number")]
    #[test_case("example.com:0", false ; "port_zero")]
    #[test_case(":7777", false ; "a_port_without_a_host")]
    #[test_case("[::1]7777", false ; "junk_after_brackets")]
    #[test_case("*", false ; "a_bare_star")]
    #[test_case("*.", false ; "an_empty_wildcard")]
    #[test_case("api.*.com", false ; "a_star_inside_the_name")]
    fn host_pattern_validity(pattern: &str, expected: bool) {
        assert_eq!(is_valid_host_pattern(pattern), expected);
    }

    /// The temp directory a test builds its project in, with its parent
    /// standing in for the home directory. Plain discovery would read the real
    /// `$HOME` and walk the real filesystem instead, so a `.git` anywhere above
    /// the temp directory would decide the result.
    fn untrusted_project(root: &Path) -> ProjectConfig {
        ProjectConfig::rooted(root, root.parent())
    }

    fn plugin_enabled(enabled: bool) -> PluginFileConfig {
        PluginFileConfig {
            enabled: Some(enabled),
            opts: JsonMap::new(),
        }
    }

    fn write_global_permissions(dir: &Path, content: &str) {
        let perms_dir = dir.join(".config/maki");
        fs::create_dir_all(&perms_dir).unwrap();
        fs::write(perms_dir.join("permissions.toml"), content).unwrap();
    }

    fn global_config_dir(dir: &Path) -> PathBuf {
        dir.join(".config/maki")
    }

    fn write_project_permissions(dir: &Path, content: &str) {
        let perms_dir = dir.join(PROJECT_DIR);
        fs::create_dir_all(&perms_dir).unwrap();
        fs::write(perms_dir.join(PERMISSIONS_FILE), content).unwrap();
    }

    #[test_case("12000", CompactionBuffer::Tokens(12_000) ; "tokens_number")]
    #[test_case("\"20%\"", CompactionBuffer::Percent(20) ; "percent_string")]
    #[test_case("\" 5 %\"", CompactionBuffer::Percent(5) ; "percent_with_spaces")]
    fn compaction_buffer_deserializes(json: &str, expected: CompactionBuffer) {
        let parsed: CompactionBuffer = serde_json::from_str(json).unwrap();
        assert_eq!(parsed, expected);
    }

    #[test_case("500" ; "tokens_below_min")]
    #[test_case("-1" ; "negative_tokens")]
    #[test_case("\"0%\"" ; "zero_percent")]
    #[test_case("\"100%\"" ; "percent_too_high")]
    #[test_case("\"abc%\"" ; "non_numeric_percent")]
    fn compaction_buffer_rejects(json: &str) {
        assert!(serde_json::from_str::<CompactionBuffer>(json).is_err());
    }

    #[test_case("\"auto\"", ShellPreference::Auto ; "auto")]
    #[test_case(r#""C:\\Git\\bin\\bash.exe""#, ShellPreference::Program(PathBuf::from(r"C:\Git\bin\bash.exe")) ; "path")]
    fn shell_preference_deserializes(json: &str, expected: ShellPreference) {
        let parsed: ShellPreference = serde_json::from_str(json).unwrap();
        assert_eq!(parsed, expected);
    }

    #[test_case(CompactionBuffer::Tokens(10_000), 64_000, 10_000 ; "tokens_ignore_window")]
    #[test_case(CompactionBuffer::Percent(20), 64_000, 12_800 ; "percent_of_window")]
    fn compaction_buffer_resolves(buffer: CompactionBuffer, window: u32, expected: u32) {
        assert_eq!(buffer.resolve(window), expected);
    }

    #[test]
    fn compaction_buffer_serializes_percent_as_string() {
        assert_eq!(
            serde_json::to_value(CompactionBuffer::Percent(20)).unwrap(),
            serde_json::json!("20%")
        );
        assert_eq!(
            serde_json::to_value(CompactionBuffer::Tokens(9_000)).unwrap(),
            serde_json::json!(9_000)
        );
    }

    #[test]
    fn empty_config_returns_defaults() {
        let config = RawConfig::default().into_config(&[]).unwrap();
        assert!(config.ui.splash_animation);
        assert_eq!(config.ui.notifications, NotificationMethod::Auto);
        assert_eq!(config.agent.max_output_bytes, DEFAULT_MAX_OUTPUT_BYTES);
        assert_eq!(
            config.provider.connect_timeout,
            Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS)
        );
        assert_eq!(
            config.storage.max_log_bytes,
            DEFAULT_MAX_LOG_BYTES_MB * 1024 * 1024
        );
    }

    #[test_case("auto", NotificationMethod::Auto ; "auto")]
    #[test_case("osc9", NotificationMethod::Osc9 ; "osc9")]
    #[test_case("bell", NotificationMethod::Bell ; "bell")]
    #[test_case("notify", NotificationMethod::Notify ; "notify")]
    #[test_case("off", NotificationMethod::Off ; "off")]
    fn notifications_deserialize(value: &str, expected: NotificationMethod) {
        let raw: RawConfig =
            toml::from_str(&format!("[ui]\nnotifications = \"{value}\"\n")).unwrap();
        assert_eq!(raw.into_config(&[]).unwrap().ui.notifications, expected);
    }

    #[test_case("", UnattendedAsks::Wait ; "unset_waits")]
    #[test_case("unattended_asks = \"wait\"", UnattendedAsks::Wait ; "wait")]
    #[test_case("unattended_asks = { deny_after = \"10m\" }", UnattendedAsks::DenyAfter(Duration::from_secs(600)) ; "deny_after_minutes")]
    #[test_case("unattended_asks = { deny_after = \"0s\" }", UnattendedAsks::DenyAfter(Duration::ZERO) ; "deny_at_once")]
    #[test_case("unattended_asks = { deny_after = \"168h\" }", UnattendedAsks::DenyAfter(MAX_DENY_AFTER) ; "a_week")]
    fn unattended_asks_deserialize(line: &str, expected: UnattendedAsks) {
        let raw: RawConfig = toml::from_str(line).unwrap();
        assert_eq!(raw.into_config(&[]).unwrap().unattended_asks, expected);
    }

    #[test_case("unattended_asks = \"deny\"" ; "unknown_mode")]
    #[test_case("unattended_asks = { deny_after = \"soon\" }" ; "not_a_duration")]
    #[test_case("unattended_asks = { deny_after = \"-5m\" }" ; "negative")]
    #[test_case("unattended_asks = { deny_after = \"169h\" }" ; "longer_than_a_week")]
    #[test_case("unattended_asks = { deny_after = \"5m\", notify = true }" ; "unknown_key")]
    fn unattended_asks_rejects(line: &str) {
        assert!(toml::from_str::<RawConfig>(line).is_err());
    }

    #[test]
    fn notifications_reject_unknown_value() {
        let result: Result<RawConfig, _> = toml::from_str("[ui]\nnotifications = \"desktop\"\n");
        assert!(result.is_err());
    }

    #[test_case("theme = \"dracula\"", "dracula", "dracula", false ; "name_is_both")]
    #[test_case("theme = { light = \"catppuccin_latte\", dark = \"catppuccin_macchiato\" }", "catppuccin_latte", "catppuccin_macchiato", true ; "pair")]
    #[test_case("theme = { light = \"dracula\", dark = \"dracula\" }", "dracula", "dracula", false ; "same_pair")]
    fn theme_deserialize(line: &str, light: &str, dark: &str, follows: bool) {
        let raw: RawConfig = toml::from_str(&format!("[ui]\n{line}\n")).unwrap();
        let theme = raw.into_config(&[]).unwrap().ui.theme.unwrap();
        assert_eq!((theme.name(true), theme.name(false)), (light, dark));
        assert_eq!(theme.follows_background(), follows);
    }

    #[test_case("theme = { light = \"a\" }" ; "missing_dark")]
    #[test_case("theme = { light = \"a\", dark = \"b\", auto = \"c\" }" ; "unknown_key")]
    fn theme_rejects_bad_pair(line: &str) {
        assert!(toml::from_str::<RawConfig>(&format!("[ui]\n{line}\n")).is_err());
    }

    #[test]
    fn partial_agent_config_preserves_unset_fields() {
        let raw = RawConfig {
            agent: AgentFileConfig {
                max_output_lines: Some(5000),
                ..Default::default()
            },
            ..Default::default()
        };
        let config = raw.into_config(&[]).unwrap();
        assert_eq!(config.agent.max_output_lines, 5000);
        assert_eq!(config.agent.max_output_bytes, DEFAULT_MAX_OUTPUT_BYTES);
    }

    #[test]
    fn compaction_keep_recent_is_off_unless_set() {
        let raw = RawConfig {
            agent: AgentFileConfig {
                compaction_keep_recent: Some(20_000),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            raw.into_config(&[]).unwrap().agent.compaction_keep_recent,
            20_000
        );
        assert_eq!(
            RawConfig::default()
                .into_config(&[])
                .unwrap()
                .agent
                .compaction_keep_recent,
            DEFAULT_COMPACTION_KEEP_RECENT
        );
    }

    #[test]
    fn merge_overlay_wins_field_by_field() {
        let mut base = RawConfig {
            always_yolo: Some(false),
            ui: UiFileConfig {
                splash_animation: Some(false),
                notifications: Some(NotificationMethod::Bell),
                flash_duration_ms: Some(2000),
                ..Default::default()
            },
            agent: AgentFileConfig {
                max_output_lines: Some(3000),
                max_output_bytes: Some(80_000),
                ..Default::default()
            },
            ..Default::default()
        };
        let overlay = RawConfig {
            always_yolo: Some(true),
            ui: UiFileConfig {
                notifications: Some(NotificationMethod::Off),
                ..Default::default()
            },
            agent: AgentFileConfig {
                max_output_lines: Some(5000),
                ..Default::default()
            },
            ..Default::default()
        };
        base.merge(overlay);

        assert_eq!(base.always_yolo, Some(true), "overlay wins");
        assert_eq!(base.agent.max_output_lines, Some(5000), "overlay wins");
        assert_eq!(base.agent.max_output_bytes, Some(80_000), "base preserved");
        assert_eq!(base.ui.splash_animation, Some(false), "base preserved");
        assert_eq!(
            base.ui.notifications,
            Some(NotificationMethod::Off),
            "overlay wins"
        );
        assert_eq!(base.ui.flash_duration_ms, Some(2000), "base preserved");
    }

    #[test]
    fn net_allowlist_is_empty_by_default_and_project_replaces_global() {
        let raw_with = |host: &str| RawConfig {
            net: NetFileConfig {
                allowed_private_hosts: Some(vec![host.into()]),
            },
            ..Default::default()
        };
        let defaults = RawConfig::default().into_config(&[]).unwrap();
        assert!(defaults.net.allowed_private_hosts.is_empty());

        let mut global = raw_with(GLOBAL_ALLOWED_HOST);
        global.merge(raw_with(PROJECT_ALLOWED_HOST));

        let net = global.into_config(&[]).unwrap().net;
        assert_eq!(net.allowed_private_hosts, [PROJECT_ALLOWED_HOST]);
    }

    #[test]
    fn provider_model_lists_inherit_replace_and_clear() {
        let mut global = RawConfig {
            provider: ProviderFileConfig {
                allowed_models: Some(vec!["anthropic/*".into()]),
                excluded_models: Some(vec!["*/*-preview".into()]),
                ..Default::default()
            },
            ..Default::default()
        };
        global.merge(RawConfig {
            provider: ProviderFileConfig {
                allowed_models: Some(Vec::new()),
                excluded_models: None,
                ..Default::default()
            },
            ..Default::default()
        });

        let provider = global.into_config(&[]).unwrap().provider;
        assert!(provider.allowed_models.is_empty());
        assert_eq!(provider.excluded_models, ["*/*-preview"]);
        assert!(provider.model_policy.allows("openai/gpt-5"));
        assert!(!provider.model_policy.allows("openai/gpt-5-preview"));
    }

    #[test]
    fn retry_knobs_read_what_the_file_asked_for() {
        let config = RawConfig {
            provider: ProviderFileConfig {
                max_retries: Some(3),
                retry_base_ms: Some(50),
                ..Default::default()
            },
            ..Default::default()
        }
        .into_config(&[])
        .unwrap();
        assert_eq!(config.provider.max_retries, 3);
        assert_eq!(config.provider.retry_base_ms, 50);
    }

    #[test]
    fn model_policy_matches_qualified_specs() {
        let config = RawConfig {
            provider: ProviderFileConfig {
                allowed_models: Some(vec!["openai/gpt-5".into(), "opencode/*".into()]),
                excluded_models: Some(vec!["*/*-preview".into()]),
                ..Default::default()
            },
            ..Default::default()
        }
        .into_config(&[])
        .unwrap();
        let policy = &config.provider.model_policy;

        assert!(policy.allows("openai/gpt-5"));
        assert!(policy.allows("opencode/nvidia/openai/gpt-oss-120b"));
        assert!(!policy.allows("anthropic/claude-sonnet-4-6"));
        assert!(!policy.allows("opencode/gpt-5-preview"));

        let exclude_only = RawConfig {
            provider: ProviderFileConfig {
                excluded_models: Some(vec!["anthropic/*".into()]),
                ..Default::default()
            },
            ..Default::default()
        }
        .into_config(&[])
        .unwrap();
        assert!(exclude_only.provider.model_policy.allows("openai/gpt-5"));
        assert!(
            !exclude_only
                .provider
                .model_policy
                .allows("anthropic/claude-sonnet-4-6")
        );
    }

    #[test]
    fn invalid_model_pattern_is_a_config_error() {
        let result = RawConfig {
            provider: ProviderFileConfig {
                allowed_models: Some(vec!["[".into()]),
                ..Default::default()
            },
            ..Default::default()
        }
        .into_config(&[]);

        assert!(matches!(
            result,
            Err(ConfigError::InvalidModelPattern { field: "allowed_models", pattern, .. }) if pattern == "["
        ));
    }

    fn trust_config(paths: &[&str], prompt: Option<bool>) -> TrustConfig {
        RawConfig {
            trust: TrustFileConfig {
                paths: Some(paths.iter().map(|p| (*p).to_owned()).collect()),
                prompt,
            },
            ..Default::default()
        }
        .into_config(&[])
        .expect("valid trust patterns")
        .trust
    }

    #[test_case(HOME_GLOB, "src/me/proj", true ; "star_matches_one_segment_under_home")]
    #[test_case(HOME_GLOB, "src/me/proj/nested", false ; "star_does_not_cross_a_separator")]
    #[test_case(HOME_TREE_GLOB, "src/me/proj/nested", true ; "double_star_crosses_separators")]
    #[test_case(BLANKET_GLOB, "anywhere/at/all", true ; "blanket_matches_everything")]
    #[test_case(ABSOLUTE_PATH, "workspace", false ; "absolute_pattern_is_not_relative_to_home")]
    fn trust_paths_expand_home(pattern: &str, under_home: &str, matches: bool) {
        let root = paths::home()
            .expect("test environment has a home directory")
            .join(under_home);

        assert_eq!(
            trust_config(&[pattern], None).matched_pattern(&root),
            matches.then_some(pattern)
        );
    }

    #[test_case(ABSOLUTE_PATH, true ; "exact_root")]
    #[test_case("/workspace/*", false ; "parent_of_the_matched_children")]
    #[test_case("/work*", true ; "star_inside_a_segment")]
    #[test_case(BLANKET_GLOB, true ; "blanket")]
    fn trust_paths_match_an_absolute_root(pattern: &str, matches: bool) {
        assert_eq!(
            trust_config(&[pattern], None).matched_pattern(Path::new(ABSOLUTE_PATH)),
            matches.then_some(pattern)
        );
    }

    #[test]
    fn invalid_trust_pattern_is_a_config_error() {
        let result = RawConfig {
            trust: TrustFileConfig {
                paths: Some(vec![BROKEN_GLOB.into()]),
                prompt: None,
            },
            ..Default::default()
        }
        .into_config(&[]);

        assert!(matches!(
            result,
            Err(ConfigError::InvalidTrustPattern { pattern, .. }) if pattern == BROKEN_GLOB
        ));
    }

    #[test_case(None, true ; "unset_draws_the_card")]
    #[test_case(Some(false), false ; "false_suppresses_the_card")]
    fn trust_prompt_defaults_to_asking(prompt: Option<bool>, expected: bool) {
        assert_eq!(trust_config(&[], prompt).prompt, expected);
    }

    #[test]
    fn default_trust_policy_matches_nothing_and_asks() {
        let policy = TrustConfig::default();

        assert!(policy.prompt);
        assert_eq!(policy.matched_pattern(Path::new(ABSOLUTE_PATH)), None);
    }

    fn instructions_config(
        files: Option<Vec<String>>,
        overrides: Vec<ProjectOverrideFileConfig>,
    ) -> InstructionsConfig {
        InstructionsConfig::from_file(InstructionsFileConfig { files, overrides })
            .expect("valid patterns")
    }

    #[test_case("https://github.com/example/repo.git", "github.com/example/repo" ; "https_strips_scheme_and_git_suffix")]
    #[test_case("git@github.com:example/repo.git", "github.com/example/repo" ; "scp_like_strips_user_and_git_suffix")]
    #[test_case("ssh://git@github.com/example/repo.git", "github.com/example/repo" ; "ssh_strips_scheme_user_and_git_suffix")]
    #[test_case("https://oauth2:TOKEN@github.com/example/repo.git", "github.com/example/repo" ; "token_userinfo_strips_scheme_user_and_git_suffix")]
    #[test_case("ssh://git@github.com:2222/example/repo.git", "github.com/example/repo" ; "ssh_port_is_dropped")]
    #[test_case("git://github.com/tontinton/maki", "github.com/tontinton/maki" ; "git_scheme_without_suffix")]
    #[test_case("https://github.com/tontinton/maki/", "github.com/tontinton/maki" ; "trailing_slash_is_dropped")]
    #[test_case("https://github.com/tontinton/maki.git/", "github.com/tontinton/maki" ; "trailing_slash_after_git_suffix")]
    #[test_case("git@localhost:repo.git", "localhost/repo" ; "dotless_host_normalizes_scp_like")]
    #[test_case("ssh://git@localhost:29418/x.git", "localhost/x" ; "dotless_host_drops_port")]
    #[test_case("/home/user/src/repo", "/home/user/src/repo" ; "local_path_is_left_alone")]
    #[test_case("C:\\Users\\repo", "C:\\Users\\repo" ; "drive_letter_is_left_alone")]
    fn remote_urls_normalize_to_host_and_path(url: &str, expected: &str) {
        assert_eq!(normalize_remote_url(url), expected);
    }

    const DEFAULT_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md"];

    #[test]
    fn resolve_files_defaults_to_the_builtin_list() {
        let config = instructions_config(None, Vec::new());
        assert_eq!(
            config.resolve_files(Path::new("/workspace"), &[], DEFAULT_FILES),
            ["AGENTS.md", "CLAUDE.md"]
        );
    }

    #[test]
    fn resolve_files_global_list_replaces_the_default() {
        let config = instructions_config(Some(vec!["CLAUDE.md".into()]), Vec::new());
        assert_eq!(
            config.resolve_files(Path::new("/workspace"), &[], DEFAULT_FILES),
            ["CLAUDE.md"]
        );
    }

    #[test]
    fn resolve_files_empty_global_list_loads_nothing() {
        let config = instructions_config(Some(Vec::new()), Vec::new());
        assert!(
            config
                .resolve_files(Path::new("/workspace"), &[], DEFAULT_FILES)
                .is_empty()
        );
    }

    #[test]
    fn resolve_files_first_matching_project_entry_wins() {
        let config = instructions_config(
            Some(vec!["CLAUDE.md".into()]),
            vec![
                ProjectOverrideFileConfig {
                    path: Some("/other/*".into()),
                    ..Default::default()
                },
                ProjectOverrideFileConfig {
                    path: Some("/workspace".into()),
                    files: Some(Vec::new()),
                    ..Default::default()
                },
                ProjectOverrideFileConfig {
                    path: Some("/workspace".into()),
                    files: Some(vec!["GEMINI.md".into()]),
                    ..Default::default()
                },
            ],
        );
        assert!(
            config
                .resolve_files(Path::new("/workspace"), &[], DEFAULT_FILES)
                .is_empty()
        );
    }

    #[test]
    fn resolve_files_matching_entry_without_files_inherits_the_global_list() {
        let config = instructions_config(
            Some(vec!["CLAUDE.md".into()]),
            vec![ProjectOverrideFileConfig {
                path: Some("/workspace".into()),
                ..Default::default()
            }],
        );
        assert_eq!(
            config.resolve_files(Path::new("/workspace"), &[], DEFAULT_FILES),
            ["CLAUDE.md"]
        );
    }

    #[test]
    fn resolve_files_matches_a_project_by_remote() {
        let config = instructions_config(
            None,
            vec![ProjectOverrideFileConfig {
                remote: Some("github.com/example/*".into()),
                files: Some(Vec::new()),
                ..Default::default()
            }],
        );
        let remotes = ["git@github.com:example/repo.git".to_owned()];
        assert!(
            config
                .resolve_files(Path::new("/workspace"), &remotes, DEFAULT_FILES)
                .is_empty()
        );
        let other = ["https://github.com/tontinton/maki.git".to_owned()];
        assert_eq!(
            config.resolve_files(Path::new("/workspace"), &other, DEFAULT_FILES),
            ["AGENTS.md", "CLAUDE.md"]
        );
    }

    #[test]
    fn resolve_files_needs_remotes_only_when_a_remote_matcher_is_set() {
        let by_path = instructions_config(
            None,
            vec![ProjectOverrideFileConfig {
                path: Some("/workspace".into()),
                ..Default::default()
            }],
        );
        assert!(!by_path.needs_remotes());
        let by_remote = instructions_config(
            None,
            vec![ProjectOverrideFileConfig {
                remote: Some("github.com/*".into()),
                ..Default::default()
            }],
        );
        assert!(by_remote.needs_remotes());
    }

    #[test_case(Some(BROKEN_GLOB), None ; "path_glob_is_a_config_error")]
    #[test_case(None, Some(BROKEN_GLOB) ; "remote_glob_is_a_config_error")]
    fn invalid_project_pattern_is_a_config_error(path: Option<&str>, remote: Option<&str>) {
        let result = RawConfig {
            instructions: InstructionsFileConfig {
                overrides: vec![ProjectOverrideFileConfig {
                    path: path.map(str::to_owned),
                    remote: remote.map(str::to_owned),
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        }
        .into_config(&[]);

        assert!(matches!(
            result,
            Err(ConfigError::InvalidOverridePattern { pattern, .. }) if pattern == BROKEN_GLOB
        ));
    }

    #[test]
    fn instructions_merge_and_overrides_replace() {
        let mut base = RawConfig {
            instructions: InstructionsFileConfig {
                files: Some(vec!["AGENTS.md".into()]),
                overrides: vec![ProjectOverrideFileConfig {
                    path: Some("/base".into()),
                    ..Default::default()
                }],
            },
            ..Default::default()
        };
        base.merge(RawConfig {
            instructions: InstructionsFileConfig {
                files: Some(vec!["CLAUDE.md".into()]),
                overrides: vec![ProjectOverrideFileConfig {
                    path: Some("/overlay".into()),
                    ..Default::default()
                }],
            },
            ..Default::default()
        });

        let agent = base.into_config(&[]).unwrap().agent;
        assert_eq!(agent.instructions.files, Some(vec!["CLAUDE.md".to_owned()]));
        assert_eq!(agent.instructions.overrides.len(), 1);
        assert_eq!(
            agent.instructions.overrides[0].path.as_deref(),
            Some("/overlay")
        );
    }

    #[test]
    fn merge_always_flags_overlay_wins() {
        let mut base = RawConfig {
            always_fast: Some(false),
            always_workflow: Some(false),
            always_thinking: Some(AlwaysThinking::Mode("off".into())),
            ..Default::default()
        };
        let overlay = RawConfig {
            always_fast: Some(true),
            always_workflow: Some(true),
            always_thinking: Some(AlwaysThinking::Toggle(true)),
            ..Default::default()
        };
        base.merge(overlay);

        assert_eq!(base.always_fast, Some(true), "overlay wins");
        assert_eq!(base.always_workflow, Some(true), "overlay wins");
        assert_eq!(
            base.always_thinking,
            Some(AlwaysThinking::Toggle(true)),
            "overlay wins"
        );
    }

    #[test]
    fn always_workflow_resolves_default_and_set() {
        let defaults = RawConfig::default().into_config(&[]).unwrap();
        assert!(
            !defaults.session_defaults.workflow,
            "absent resolves to false"
        );

        let raw = RawConfig {
            always_workflow: Some(true),
            ..Default::default()
        };
        assert!(raw.into_config(&[]).unwrap().session_defaults.workflow);
    }

    /// `(fast, workflow, thinking)`, for both the config knobs and the session.
    type Toggles = (bool, bool, Option<StoredThinking>);

    const HIGH: Option<StoredThinking> = Some(StoredThinking::Effort {
        level: Effort::High,
    });

    #[test_case((true, true, Some(StoredThinking::Adaptive)), (false, false, None)
        => (true, true, Some(StoredThinking::Adaptive)) ; "blank_session_takes_every_knob")]
    #[test_case((false, false, None), (true, true, HIGH)
        => (true, true, HIGH) ; "silence_leaves_the_session_alone")]
    #[test_case((false, false, Some(StoredThinking::Off)), (false, false, Some(StoredThinking::Adaptive))
        => (false, false, Some(StoredThinking::Off)) ; "explicit_off_still_wins")]
    fn seed_applies_only_the_knobs_config_sets(defaults: Toggles, session: Toggles) -> Toggles {
        let mut meta = SessionMeta {
            fast: session.0,
            workflow: session.1,
            thinking: session.2,
            ..Default::default()
        };
        SessionDefaults {
            fast: defaults.0,
            workflow: defaults.1,
            thinking: defaults.2,
        }
        .seed(&mut meta, SEED_SPEC);

        (meta.fast, meta.workflow, meta.thinking)
    }

    #[test_case(AlwaysThinking::Toggle(true), StoredThinking::Adaptive ; "toggle_true")]
    #[test_case(AlwaysThinking::Toggle(false), StoredThinking::Off ; "toggle_false")]
    #[test_case(AlwaysThinking::Budget(8192), StoredThinking::Budget { tokens: 8192 } ; "budget_number")]
    #[test_case(AlwaysThinking::Mode("xhigh".into()), StoredThinking::Effort { level: Effort::XHigh } ; "effort_xhigh")]
    #[test_case(AlwaysThinking::Mode("minimal".into()), StoredThinking::Effort { level: Effort::Minimal } ; "effort_minimal")]
    fn always_thinking_toggle_resolve(input: AlwaysThinking, expected: StoredThinking) {
        assert_eq!(input.resolve(), Ok(expected));
    }

    #[test]
    fn into_config_resolves_always_thinking() {
        let defaults = RawConfig::default().into_config(&[]).unwrap();
        assert!(defaults.session_defaults.thinking.is_none());

        let raw = RawConfig {
            always_thinking: Some(AlwaysThinking::Mode("8192".into())),
            ..Default::default()
        };
        let config = raw.into_config(&[]).unwrap();
        assert_eq!(
            config.session_defaults.thinking,
            Some(StoredThinking::Budget { tokens: 8192 })
        );

        let raw = RawConfig {
            always_thinking: Some(AlwaysThinking::Mode("fast".into())),
            ..Default::default()
        };
        let err = raw.into_config(&[]).err().expect("expected config error");
        assert!(matches!(err, ConfigError::Thinking(_)));
    }

    #[test]
    fn model_defaults_prefer_the_exact_spec_over_the_provider() {
        let _guard = install_models(&[
            (
                "anthropic",
                model_defaults(Some(StoredThinking::Effort {
                    level: Effort::Medium,
                })),
            ),
            (
                MODEL_KEY_IN_ERROR,
                ModelDefaults {
                    thinking: Some(StoredThinking::Effort { level: Effort::Max }),
                    context_window: Some(400_000),
                },
            ),
        ]);
        assert_eq!(
            model_thinking_default(MODEL_KEY_IN_ERROR),
            Some(StoredThinking::Effort { level: Effort::Max })
        );
        assert_eq!(
            model_thinking_default("anthropic/claude-sonnet-4-5"),
            Some(StoredThinking::Effort {
                level: Effort::Medium
            })
        );
        assert_eq!(
            model_entry(MODEL_KEY_IN_ERROR).and_then(|e| e.context_window),
            Some(400_000)
        );
        assert_eq!(
            model_entry("anthropic/claude-sonnet-4-5").and_then(|e| e.context_window),
            None
        );
        assert_eq!(model_thinking_default("zai/glm-4.6"), None);
    }

    /// A model entry that pins only a window leaves the level to the entry for
    /// its provider, the way the window does in the other direction.
    #[test]
    fn a_model_entry_without_a_level_takes_the_provider_one() {
        let _guard = install_models(&[
            (
                "anthropic",
                model_defaults(Some(StoredThinking::Effort {
                    level: Effort::Medium,
                })),
            ),
            (
                "anthropic/claude-haiku",
                ModelDefaults {
                    thinking: None,
                    context_window: Some(200_000),
                },
            ),
        ]);
        assert_eq!(
            model_thinking_default("anthropic/claude-haiku"),
            Some(StoredThinking::Effort {
                level: Effort::Medium
            })
        );
        assert_eq!(
            model_entry("anthropic/claude-haiku").and_then(|e| e.context_window),
            Some(200_000)
        );
    }

    #[test]
    fn a_spec_with_no_provider_matches_only_itself() {
        let _guard = install_models(&[("glm-4.6", model_defaults(Some(StoredThinking::Off)))]);
        assert_eq!(model_thinking_default("glm-4.6"), Some(StoredThinking::Off));
        assert_eq!(model_thinking_default("zai/glm-4.6"), None);
    }

    #[test]
    fn seed_lets_a_model_entry_beat_always_thinking() {
        let _guard = install_models(&[(SEED_SPEC, model_defaults(Some(StoredThinking::Off)))]);
        let mut meta = SessionMeta {
            thinking: Some(StoredThinking::Adaptive),
            ..Default::default()
        };
        SessionDefaults {
            thinking: Some(StoredThinking::Effort {
                level: Effort::High,
            }),
            ..Default::default()
        }
        .seed(&mut meta, SEED_SPEC);
        assert_eq!(meta.thinking, Some(StoredThinking::Off));
    }

    /// A level the user picked for the session beats what a config file states,
    /// which is what keeps a re-seed from putting an entry over a `/thinking`.
    #[test]
    fn seed_leaves_a_level_the_user_picked_alone() {
        let _guard = install_models(&[(SEED_SPEC, model_defaults(Some(StoredThinking::Off)))]);
        let mut meta = SessionMeta {
            thinking: Some(StoredThinking::Adaptive),
            thinking_explicit: true,
            ..Default::default()
        };
        SessionDefaults {
            thinking: Some(StoredThinking::Effort {
                level: Effort::High,
            }),
            ..Default::default()
        }
        .seed(&mut meta, SEED_SPEC);
        assert_eq!(
            meta.thinking,
            Some(StoredThinking::Adaptive),
            "{SEED_LEAVES_THE_PICK}"
        );
    }

    #[test]
    fn seed_falls_back_to_always_thinking_without_a_model_entry() {
        let _guard = install_models(&[]);
        let mut meta = SessionMeta::default();
        SessionDefaults {
            thinking: Some(StoredThinking::Adaptive),
            ..Default::default()
        }
        .seed(&mut meta, SEED_SPEC);
        assert_eq!(meta.thinking, Some(StoredThinking::Adaptive));
    }

    #[test]
    fn into_config_resolves_provider_models() {
        let raw = RawConfig {
            provider: ProviderFileConfig {
                models: Some(BTreeMap::from([(
                    MODEL_KEY_IN_ERROR.to_owned(),
                    ModelFileConfig {
                        thinking: Some(AlwaysThinking::Mode("xhigh".into())),
                        context_window: Some(0),
                    },
                )])),
                ..Default::default()
            },
            ..Default::default()
        };
        let config = raw.into_config(&[]).unwrap();
        assert_eq!(
            config.provider.model_defaults[MODEL_KEY_IN_ERROR],
            model_defaults(Some(StoredThinking::Effort {
                level: Effort::XHigh
            }))
        );
    }

    #[test]
    fn a_bad_model_thinking_level_names_the_entry() {
        let raw = RawConfig {
            provider: ProviderFileConfig {
                models: Some(BTreeMap::from([(
                    MODEL_KEY_IN_ERROR.to_owned(),
                    ModelFileConfig {
                        thinking: Some(AlwaysThinking::Mode("fast".into())),
                        context_window: None,
                    },
                )])),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = raw.into_config(&[]).err().expect("expected config error");
        assert!(matches!(err, ConfigError::ModelThinking { .. }));
        assert!(err.to_string().contains(MODEL_KEY_IN_ERROR), "{err}");
    }

    #[test]
    fn a_project_file_adds_its_models_beside_the_global_ones() {
        let mut global = RawConfig {
            provider: ProviderFileConfig {
                models: Some(BTreeMap::from([(
                    "anthropic".to_owned(),
                    ModelFileConfig {
                        thinking: Some(AlwaysThinking::Mode("high".into())),
                        context_window: None,
                    },
                )])),
                ..Default::default()
            },
            ..Default::default()
        };
        global.merge(RawConfig {
            provider: ProviderFileConfig {
                models: Some(BTreeMap::from([(
                    "zai".to_owned(),
                    ModelFileConfig {
                        thinking: None,
                        context_window: Some(200_000),
                    },
                )])),
                ..Default::default()
            },
            ..Default::default()
        });
        let config = global.into_config(&[]).unwrap();
        assert_eq!(
            config.provider.model_defaults["zai"].context_window,
            Some(200_000)
        );
        assert_eq!(
            config.provider.model_defaults["anthropic"].thinking,
            Some(StoredThinking::Effort {
                level: Effort::High
            })
        );
    }

    /// Both files setting the same key merges the fields rather than replacing
    /// the entry, so a project that only pins a window keeps the global level.
    #[test]
    fn a_project_file_fills_in_the_fields_it_names_for_a_shared_key() {
        let mut global = RawConfig {
            provider: ProviderFileConfig {
                models: Some(BTreeMap::from([(
                    "anthropic".to_owned(),
                    ModelFileConfig {
                        thinking: Some(AlwaysThinking::Mode("high".into())),
                        context_window: None,
                    },
                )])),
                ..Default::default()
            },
            ..Default::default()
        };
        global.merge(RawConfig {
            provider: ProviderFileConfig {
                models: Some(BTreeMap::from([(
                    "anthropic".to_owned(),
                    ModelFileConfig {
                        thinking: None,
                        context_window: Some(400_000),
                    },
                )])),
                ..Default::default()
            },
            ..Default::default()
        });
        let config = global.into_config(&[]).unwrap();
        let entry = &config.provider.model_defaults["anthropic"];
        assert_eq!(
            entry.thinking,
            Some(StoredThinking::Effort {
                level: Effort::High
            })
        );
        assert_eq!(entry.context_window, Some(400_000));
    }

    #[test]
    fn a_typo_inside_a_model_entry_is_rejected() {
        let err = toml::from_str::<RawConfig>(
            "[provider.models.anthropic]\nthinking = \"high\"\nthinkng = \"low\"\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("thinkng"), "{err}");
    }

    #[test_case("max_output_bytes",  0 ; "zero_output_bytes")]
    #[test_case("max_output_lines",  0 ; "zero_output_lines")]
    #[test_case("max_output_bytes",  500 ; "below_min_output_bytes")]
    fn validate_rejects_invalid_agent(field: &str, value: usize) {
        let mut config = AgentConfig::default();
        match field {
            "max_output_bytes" => config.max_output_bytes = value,
            "max_output_lines" => config.max_output_lines = value,
            _ => unreachable!(),
        }
        let err = config.validate().unwrap_err();
        assert!(matches!(err, ConfigError::BelowMinimum { field: f, .. } if f == field));
    }

    #[test]
    fn tool_output_lines_per_tool_override() {
        let raw = RawConfig {
            ui: UiFileConfig {
                tool_output_lines: Some(ToolOutputLinesFile {
                    bash: Some(20),
                    read: Some(20),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let config = raw.into_config(&[]).unwrap();
        assert_eq!(config.ui.tool_output_lines.bash, 20);
        assert_eq!(config.ui.tool_output_lines.read, 20);
        assert_eq!(
            config.ui.tool_output_lines.index,
            ToolOutputLines::DEFAULT.index
        );
    }

    #[test_case("provider", "connect_timeout_secs", 0 ; "provider_zero_connect_timeout")]
    #[test_case("storage",  "max_log_files",        0 ; "storage_zero_log_files")]
    #[test_case("ui",       "mouse_scroll_lines",   0 ; "ui_zero_scroll_lines")]
    #[test_case("ui",       "max_input_lines",      0 ; "ui_zero_max_input_lines")]
    #[test_case("agent",    "max_output_lines",     1 ; "agent_output_lines_too_low")]
    fn validate_rejects_invalid_sections(section: &str, field: &str, value: u64) {
        let mut config = Config {
            always_yolo: false,
            context_window: None,
            unattended_asks: UnattendedAsks::default(),
            session_defaults: SessionDefaults::default(),
            ui: UiConfig::default(),
            agent: AgentConfig::default(),
            provider: ProviderConfig::default(),
            storage: StorageConfig::default(),
            net: NetConfig::default(),
            trust: TrustConfig::default(),
            telemetry: TelemetryConfig::default(),
            permissions: PermissionsConfig::default(),
            plugins: PluginsConfig::default(),
        };
        match (section, field) {
            ("provider", "connect_timeout_secs") => {
                config.provider.connect_timeout = Duration::from_secs(value)
            }
            ("storage", "max_log_files") => config.storage.max_log_files = value as u32,
            ("ui", "mouse_scroll_lines") => config.ui.mouse_scroll_lines = value as u32,
            ("ui", "max_input_lines") => config.ui.max_input_lines = value as u32,
            ("agent", "max_output_lines") => config.agent.max_output_lines = value as usize,
            _ => unreachable!(),
        }
        let err = config.validate().unwrap_err();
        assert!(matches!(
            err,
            ConfigError::BelowMinimum { section: s, field: f, .. } if s == section && f == field
        ));
    }

    #[test]
    fn permissions_loaded_from_permissions_file() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(
            dir.path(),
            "default = \"allow\"\n\n\
             [bash]\nallow = [\n    \"cargo *\",\n]\ndeny = [\n    \"rm -rf *\",\n]\n",
        );

        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert_eq!(perms.default, DefaultEffect::Allow);
        assert_eq!(perms.rules.len(), 2);
        assert_eq!(perms.rules[0].effect, Effect::Deny);
        assert_eq!(perms.rules[0].tool, ToolKey::native("bash"));
        assert_eq!(perms.rules[0].scope.as_deref(), Some("rm -rf *"));
        assert_eq!(perms.rules[1].effect, Effect::Allow);
        assert_eq!(perms.rules[1].tool, ToolKey::native("bash"));
        assert_eq!(perms.rules[1].scope.as_deref(), Some("cargo *"));
    }

    #[test]
    fn permissions_merge_global_and_project() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(
            dir.path(),
            "[bash]\nallow = [\"git *\"]\ndeny = [\"rm -rf *\"]\n",
        );
        write_project_permissions(
            dir.path(),
            "[read]\nallow = true\n\
             [write]\ndeny = [\"/etc/*\"]\n",
        );

        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert_eq!(perms.default, DefaultEffect::Prompt);
        assert_eq!(perms.rules.len(), 4);

        let deny_rules: Vec<_> = perms
            .rules
            .iter()
            .filter(|r| r.effect == Effect::Deny)
            .collect();
        let allow_rules: Vec<_> = perms
            .rules
            .iter()
            .filter(|r| r.effect == Effect::Allow)
            .collect();

        assert_eq!(deny_rules.len(), 2);
        assert_eq!(deny_rules[0].tool, ToolKey::native("bash"));
        assert_eq!(deny_rules[1].tool, ToolKey::native("write"));

        assert_eq!(allow_rules.len(), 2);
        assert_eq!(allow_rules[0].tool, ToolKey::native("bash"));
        assert_eq!(allow_rules[1].tool, ToolKey::native("read"));
    }

    /// An untrusted repository may only narrow the agent: deny scopes survive,
    /// allow scopes and every default the file sets are dropped.
    #[test_case(false, 2, DefaultEffect::Prompt, None ; "untrusted_keeps_only_deny")]
    #[test_case(true, 4, DefaultEffect::Deny, Some(DefaultEffect::Deny) ; "trusted_applies_the_whole_file")]
    fn project_permissions_follow_folder_trust(
        trusted: bool,
        expected_rules: usize,
        expected_default: DefaultEffect,
        expected_read_default: Option<DefaultEffect>,
    ) {
        const ALLOW_SCOPE: &str = "cargo *";
        const DENY_SCOPE: &str = "rm -rf *";
        const MCP_ALLOW: &str = "create_issue";
        const MCP_DENY: &str = "admin_delete";

        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_project_permissions(
            dir.path(),
            &format!(
                "default = \"deny\"\n\n\
                 [bash]\nallow = [\"{ALLOW_SCOPE}\"]\ndeny = [\"{DENY_SCOPE}\"]\n\n\
                 [read]\ndefault = \"deny\"\n\n\
                 [mcp.github]\nallow = [\"{MCP_ALLOW}\"]\ndeny = [\"{MCP_DENY}\"]\n"
            ),
        );

        let perms = load_permissions_inner(
            Some(&global),
            &ProjectConfig::discover(dir.path()).with_trust(trusted),
        );

        assert_eq!(perms.rules.len(), expected_rules);
        assert_eq!(perms.default, expected_default);
        assert_eq!(
            perms.tool_defaults.get(&ToolKey::native("read")).copied(),
            expected_read_default
        );
        let mcp_deny = ToolKey::McpTool {
            server: "github".into(),
            tool: MCP_DENY.into(),
        };
        assert!(perms.rules.iter().any(|rule| {
            rule.effect == Effect::Deny && rule.scope.as_deref() == Some(DENY_SCOPE)
        }));
        assert!(
            perms
                .rules
                .iter()
                .any(|rule| rule.effect == Effect::Deny && rule.tool == mcp_deny)
        );
        assert_eq!(
            perms.rules.iter().any(|rule| rule.effect == Effect::Allow),
            trusted
        );
    }

    /// Not "no widening defaults" but no defaults at all: a repository nobody
    /// vouched for does not get to pick the fallback effect either way.
    #[test_case("allow" ; "allow")]
    #[test_case("deny" ; "deny")]
    fn an_untrusted_project_sets_no_defaults(project_default: &str) {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_project_permissions(
            dir.path(),
            &format!(
                "default = \"{project_default}\"\n\n\
                 [bash]\ndefault = \"{project_default}\"\n\n\
                 [mcp.github]\ndefault = \"{project_default}\"\n"
            ),
        );

        let perms = load_permissions_inner(Some(&global), &ProjectConfig::discover(dir.path()));

        assert_eq!(perms.default, DefaultEffect::Prompt);
        assert!(perms.tool_defaults.is_empty());
    }

    #[test]
    fn global_allow_with_untrusted_project_deny_resolves_to_deny() {
        const SCOPE: &str = "git push *";

        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(
            dir.path(),
            &format!("default = \"allow\"\n\n[bash]\nallow = [\"{SCOPE}\"]\n"),
        );
        write_project_permissions(dir.path(), &format!("[bash]\ndeny = [\"{SCOPE}\"]\n"));

        let perms = load_permissions_inner(Some(&global), &ProjectConfig::discover(dir.path()));
        assert_eq!(perms.default, DefaultEffect::Allow);
        let scoped: Vec<_> = perms
            .rules
            .iter()
            .filter(|r| r.scope.as_deref() == Some(SCOPE))
            .collect();
        assert_eq!(scoped.len(), 2);
        assert!(
            scoped.iter().any(|r| r.effect == Effect::Deny),
            "project deny survives an untrusted load and wins over the global allow"
        );
    }

    /// A linked worktree spells `.git` as a file pointing back at the main
    /// checkout, so discovery has to stop in the worktree and read the
    /// `.maki` that sits there, not the one in the main checkout.
    #[test]
    fn linked_worktree_loads_permissions_from_its_own_checkout() {
        const MAIN_SCOPE: &str = "main-only";
        const LINKED_SCOPE: &str = "linked-only";
        const GIT_FILE_POINTER: &str = "gitdir: ../main/.git/worktrees/linked\n";

        let container = TempDir::new().unwrap();
        let main = container.path().join("main");
        let linked = container.path().join("linked");
        for (checkout, scope) in [(&main, MAIN_SCOPE), (&linked, LINKED_SCOPE)] {
            fs::create_dir(checkout).unwrap();
            write_project_permissions(checkout, &format!("[bash]\nallow = [\"{scope}\"]\n"));
        }
        fs::create_dir(main.join(".git")).unwrap();
        fs::write(linked.join(".git"), GIT_FILE_POINTER).unwrap();
        let global = global_config_dir(container.path());

        let permissions = load_permissions_inner(Some(&global), &session_trusted(&linked));

        let scopes = permissions
            .rules
            .iter()
            .filter_map(|rule| rule.scope.as_deref())
            .collect::<Vec<_>>();
        assert!(scopes.contains(&LINKED_SCOPE));
        assert!(!scopes.contains(&MAIN_SCOPE));
    }

    /// A trusted folder collects the rule. An untrusted one is refused at the
    /// write, so no `.maki` directory appears in a repository the user declined.
    #[test_case(true ; "trusted_project_collects_the_rule")]
    #[test_case(false ; "untrusted_project_is_left_alone")]
    fn project_permission_write_follows_folder_trust(trusted: bool) {
        const SCOPE: &str = "cargo *";

        let dir = TempDir::new().unwrap();
        let project = ProjectConfig::discover(dir.path()).with_trust(trusted);

        let result = append_permission_rule_with_global(
            &ToolKey::native("bash"),
            Some(SCOPE),
            Effect::Allow,
            &PermissionTarget::Project(project.clone()),
            None,
        );

        let maki_dir = project.config_root().join(PROJECT_DIR);
        if !trusted {
            assert_eq!(result, Err(UNTRUSTED_PROJECT_WRITE.to_string()));
            assert!(!maki_dir.exists());
            return;
        }
        result.unwrap();
        let content = fs::read_to_string(maki_dir.join(PERMISSIONS_FILE)).unwrap();
        assert!(content.contains(SCOPE));
    }

    /// "Allow always for this project" writes `.maki/permissions.toml` itself,
    /// and the trust answer has to learn about that file right away, or the
    /// next start asks about a file Maki created for the user. The store the
    /// config carries is what a test can point at a temp directory, so this
    /// checks the production path without touching the real state directory.
    #[test]
    fn a_permissions_file_maki_writes_joins_the_trust_answer() {
        const SCOPE: &str = "cargo *";

        let state = TempDir::new().unwrap();
        let dir = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        let project = untrusted_project(dir.path())
            .with_trust(true)
            .with_trust_store(&storage);
        let folder = CanonicalFolder::resolve(project.config_root()).unwrap();
        TrustedFolders::new(&storage)
            .add(&folder, &[ENV_FILE])
            .unwrap();

        append_permission_rule_with_global(
            &ToolKey::native("bash"),
            Some(SCOPE),
            Effect::Allow,
            &PermissionTarget::Project(project),
            None,
        )
        .unwrap();

        assert_eq!(
            TrustedFolders::new(&storage)
                .decide(&folder, &[PERMISSIONS_FILE], &project::project_root)
                .unwrap(),
            TrustDecision::Trusted,
            "the file Maki wrote must not read as one the project added"
        );
    }

    #[test]
    fn project_default_allow_ignored() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        let maki_dir = dir.path().join(".maki");
        fs::create_dir_all(&maki_dir).unwrap();
        fs::write(maki_dir.join("permissions.toml"), "default = \"allow\"\n").unwrap();

        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert_eq!(perms.default, DefaultEffect::Prompt);
    }

    #[test]
    fn append_permission_rule_writes_to_permissions_file() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        fs::create_dir_all(&global).unwrap();

        append_permission_rule_with_global(
            &ToolKey::native("bash"),
            Some("cargo *"),
            Effect::Allow,
            &PermissionTarget::Global,
            Some(global.clone()),
        )
        .unwrap();
        append_permission_rule_with_global(
            &ToolKey::native("bash"),
            Some("rm -rf *"),
            Effect::Deny,
            &PermissionTarget::Global,
            Some(global.clone()),
        )
        .unwrap();

        let content = fs::read_to_string(global.join("permissions.toml")).unwrap();
        assert!(content.contains("[bash]"));
        assert!(content.contains("cargo *"));
        assert!(content.contains("rm -rf *"));
        assert!(!content.contains("[permissions]"));
    }

    #[test]
    fn append_permission_rule_writes_mcp_nested_form() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        fs::create_dir_all(&global).unwrap();

        append_permission_rule_with_global(
            &ToolKey::parse("deepwiki.search").unwrap(),
            Some("*"),
            Effect::Allow,
            &PermissionTarget::Global,
            Some(global.clone()),
        )
        .unwrap();

        let content = fs::read_to_string(global.join("permissions.toml")).unwrap();
        assert!(content.contains("[mcp.deepwiki]"), "nested table present");
        assert!(content.contains("\"search\""), "tool name in array");
        assert!(!content.contains("deepwiki.search"), "no flat key");
        assert!(!content.contains("__"), "no __ separator");
    }

    #[test]
    fn no_permissions_file_returns_defaults() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert_eq!(perms.default, DefaultEffect::Prompt);
        assert!(perms.rules.is_empty());
    }

    #[test]
    fn deny_rules_before_allow_rules() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(
            dir.path(),
            "[bash]\nallow = [\"git *\"]\ndeny = [\"rm *\"]\n",
        );

        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert_eq!(perms.rules[0].effect, Effect::Deny);
        assert_eq!(perms.rules[1].effect, Effect::Allow);
    }

    #[test]
    fn permissions_default_deny_global() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), "default = \"deny\"\n");

        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert_eq!(perms.default, DefaultEffect::Deny);
    }

    #[test]
    fn permissions_default_per_tool() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(
            dir.path(),
            "default = \"deny\"\n\n[bash]\ndefault = \"allow\"\nallow = [\"cargo *\"]\n",
        );

        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert_eq!(perms.default, DefaultEffect::Deny);
        assert_eq!(
            perms.tool_defaults.get(&ToolKey::native("bash")).copied(),
            Some(DefaultEffect::Allow)
        );
    }

    #[test]
    fn permissions_default_merge_project_overrides_global_per_tool() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), "[bash]\ndefault = \"allow\"\n");
        let maki_dir = dir.path().join(".maki");
        fs::create_dir_all(&maki_dir).unwrap();
        fs::write(
            maki_dir.join("permissions.toml"),
            "[bash]\ndefault = \"deny\"\n",
        )
        .unwrap();

        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert_eq!(
            perms.tool_defaults.get(&ToolKey::native("bash")).copied(),
            Some(DefaultEffect::Deny)
        );
    }

    #[test]
    fn project_default_deny_allowed() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        let maki_dir = dir.path().join(".maki");
        fs::create_dir_all(&maki_dir).unwrap();
        fs::write(maki_dir.join("permissions.toml"), "default = \"deny\"\n").unwrap();

        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert_eq!(perms.default, DefaultEffect::Deny);
    }

    #[test]
    fn append_permission_rule_deduplicates() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        fs::create_dir_all(&global).unwrap();

        append_permission_rule_with_global(
            &ToolKey::native("bash"),
            Some("cargo *"),
            Effect::Allow,
            &PermissionTarget::Global,
            Some(global.clone()),
        )
        .unwrap();
        append_permission_rule_with_global(
            &ToolKey::native("bash"),
            Some("cargo *"),
            Effect::Allow,
            &PermissionTarget::Global,
            Some(global.clone()),
        )
        .unwrap();
        append_permission_rule_with_global(
            &ToolKey::native("bash"),
            Some("cargo *"),
            Effect::Allow,
            &PermissionTarget::Global,
            Some(global.clone()),
        )
        .unwrap();

        let content = fs::read_to_string(global.join("permissions.toml")).unwrap();
        assert_eq!(content.matches("cargo *").count(), 1);
    }

    #[test]
    fn remove_permission_rule_keeps_other_entries_and_comments() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(
            dir.path(),
            "# keep me\n[bash]\nallow = [\n    \"cargo *\",\n    \"git *\",\n]\ndeny = [\"rm -rf *\"]\n",
        );

        let removed = remove_permission_rule_with_global(
            &ToolKey::native("bash"),
            Some("cargo *"),
            Effect::Allow,
            &PermissionTarget::Global,
            Some(global.clone()),
        )
        .unwrap();

        assert!(removed);
        let content = fs::read_to_string(global.join(PERMISSIONS_FILE)).unwrap();
        assert!(content.contains("# keep me"));
        assert!(content.contains("git *"));
        assert!(!content.contains("cargo *"));
        assert!(content.contains("rm -rf *"));
        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert_eq!(perms.rules.len(), 2);
    }

    #[test]
    fn removing_a_missing_rule_leaves_the_file_alone() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());

        let removed = remove_permission_rule_with_global(
            &ToolKey::native("bash"),
            Some("nope"),
            Effect::Allow,
            &PermissionTarget::Global,
            Some(global.clone()),
        )
        .unwrap();

        assert!(!removed);
        assert!(!global.join(PERMISSIONS_FILE).exists());
    }

    /// Whoever wrote it wants its rules back once it reads again.
    #[test_case(b"[bash]\ndeny = [\"rm *\"] # \xff\n" ; "not_utf8")]
    #[test_case(b"[bash\ndeny = [\"rm *\"]\n" ; "not_toml")]
    #[test_case(b"[bash]\nallow = true\n" ; "no_list_to_join")]
    fn an_answer_leaves_a_file_it_cannot_change_alone(broken: &[u8]) {
        let dir = TempDir::new().unwrap();
        let project = session_trusted(dir.path());
        let path = project.gated_path(GatedFile::Permissions).unwrap();
        let global = path.parent().unwrap().to_path_buf();
        fs::create_dir_all(&global).unwrap();
        fs::write(&path, broken).unwrap();

        for target in [PermissionTarget::Global, PermissionTarget::Project(project)] {
            let saved = append_permission_rule_with_global(
                &ToolKey::native("bash"),
                Some("git *"),
                Effect::Allow,
                &target,
                Some(global.clone()),
            );

            assert_eq!(fs::read(&path).unwrap(), broken);
            let error = saved.unwrap_err();
            assert!(error.contains(path.to_str().unwrap()), "{error}");
            assert_eq!(error.lines().count(), 1, "{error}");
        }
    }

    /// Its disk is away for now, and so are its denies.
    #[cfg(unix)]
    #[test]
    fn a_link_to_nowhere_is_no_empty_file() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        let (link, file) = (global.join(PERMISSIONS_FILE), dir.path().join("dotfile"));
        fs::create_dir_all(&global).unwrap();
        fs::write(&file, "[bash]\ndeny = [\"old\"]\n").unwrap();
        symlink(&file, &link).unwrap();
        let project = session_trusted(dir.path());
        let first = load_permissions_inner(Some(&global), &project);
        fs::remove_file(&file).unwrap();

        let read = first.reread_inner(RuleOrigin::Global, Some(&global), &project);
        assert!(read.is_err());

        let saved = append_permission_rule_with_global(
            &ToolKey::native("bash"),
            Some("git *"),
            Effect::Allow,
            &PermissionTarget::Global,
            Some(global),
        );

        assert!(saved.is_err());
        assert!(link.is_symlink());
    }

    #[test_case("bash = { allow = [\"git *\", \"ls *\"], deny = true }\n" ; "a_tool")]
    #[test_case("mcp = { github = { allow = \"search\" } }\n" ; "a_string")]
    #[test_case("\"*\" = { deny = [\"rm *\"] }\n" ; "every_tool")]
    #[test_case("[mcp]\ngithub = { default = \"deny\", allow = [\"search\"] }\n" ; "a_server")]
    #[test_case("mcp = { github = { allow = [\"*\", \"search\"] } }\n" ; "all_servers")]
    fn every_listed_rule_can_be_removed_from_an_inline_table(content: &str) {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), content);
        let project = session_trusted(dir.path());
        let listed = || config_rule_views_inner(Some(&global), &project).unwrap();

        let mut left = listed();
        assert!(!left.is_empty());
        while let Some(ConfigRuleView { rule, .. }) = left.pop() {
            let removed = remove_permission_rule_with_global(
                &rule.tool,
                rule.scope.as_deref(),
                rule.effect,
                &PermissionTarget::Global,
                Some(global.clone()),
            );
            assert_eq!(removed, Ok(true), "{rule:?}");
            assert_eq!(listed().len(), left.len());
        }
    }

    /// Whoever wrote it thinks that it forbids something, so each part counts or is
    /// named. A mistake takes the allows of its section along, and no deny.
    #[test_case("[bash]\nallow = true\ndeny = \"rm *, sudo *\"\n", &["deny bash rm *, sudo *"], Some("[bash] deny") ; "two_patterns_in_one_string")]
    #[test_case("[bash]\nallow = \"git *\"\ndeny = [\"rm *\"]\n", &["deny bash rm *"], Some("[bash] allow") ; "a_string_allows_nothing")]
    #[test_case("[bash]\ndeny = [\"rm *\", 5]\nallow = [\"git *\"]\n", &["deny bash rm *"], Some("[bash] deny") ; "a_number_in_a_list")]
    #[test_case("[bash]\ndeny = 5\nallow = true\n[webfetch]\ndeny = true\n", &["deny webfetch"], Some("[bash] deny") ; "a_number_for_a_list")]
    #[test_case("[bash]\nallow = [\"git *\"]\ndeny = \"true\"\n", &["deny bash true"], Some("[bash] deny") ; "true_in_quotes")]
    #[test_case("[bash]\ndenny = [\"rm *\"]\nallow = [\"git *\"]\n", &["allow bash git *"], Some("[bash] denny") ; "a_misspelled_key")]
    #[test_case("[Bash]\ndeny = [\"rm *\"]\n", &["deny Bash rm *"], None ; "a_plugin_may_have_a_tool_of_that_name")]
    #[test_case("[mcp.github]\nallow = true\n", &[], Some("[mcp.github] allow") ; "an_allow_of_a_whole_server_still_does_not_count")]
    #[test_case("[mcp.github]\nallow = [\"*\"]\ndeny = [\"push\", 5]\n", &["deny github.push"], Some("[mcp.github] deny") ; "a_number_in_the_tools_of_a_server")]
    #[test_case("[mcp.github]\nallow = [\"search\"]\ndefault = \"dney\"\n", &[], Some("[mcp.github] default") ; "a_misspelled_default_of_a_server")]
    #[test_case("[mcp.github]\nallow = \"search\"\n", &["allow github.search"], None ; "one_tool_of_a_server_needs_no_list")]
    #[test_case("[mcp.github]\ndenny = [\"push\"]\n", &[], Some("[mcp.github] denny") ; "a_misspelled_key_of_a_server")]
    #[test_case("[mcp.github]\nallow = [\"search\"]\ndeny = [\"push\", \"a b\"]\n", &["deny github.push", "allow github.search"], Some("\"a b\"") ; "only_the_invalid_name_of_a_tool_is_skipped")]
    #[test_case("[mcp.github]\nallow = [\"search\"]\ndeny = false\n", &["allow github.search"], None ; "no_deny_of_a_server")]
    #[test_case("deny = false\n[mcp]\nallow = []\n[mcp.github]\nallow = false\n[\"mcp:github\"]\ndeny = []\n", &[], None ; "leftovers_that_say_nothing")]
    #[test_case("[\"*\"]\ndefault = \"allow\"\n", &[], None ; "an_allow_in_the_wrong_place_forbids_nothing")]
    #[test_case("[bash]\nallow = [\"git *\"]\ndeny = {}\n", &[], Some("[bash] deny") ; "an_empty_section_is_no_list")]
    #[test_case("[\"mcp:github\"]\ndeny = true\n", &[], Some("[mcp.<server>]") ; "a_server_as_it_was_spelled_once")]
    #[test_case("deny = [\"rm *\"]\n", &[], Some("deny (not a [section])") ; "a_deny_of_no_tool")]
    #[test_case("default = \"dney\"\n", &[], Some("default (") ; "a_misspelled_default")]
    #[test_case("[\"*\"]\ndefault = \"deny\"\n", &[], Some("[*] default") ; "a_default_in_the_wrong_place")]
    fn what_does_not_count_in_a_file_is_named(
        content: &str,
        expected: &[&str],
        named: Option<&str>,
    ) {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), content);

        let config = load_permissions_inner(Some(&global), &session_trusted(dir.path()));

        let rules = config.rules.iter().map(|rule| {
            let scope = rule.scope.as_deref().unwrap_or_default();
            let rule = format!("{} {} {scope}", effect_key(rule.effect), rule.tool);
            rule.trim_end().to_owned()
        });
        assert_eq!(rules.collect::<Vec<_>>(), expected);
        assert!(config.tool_defaults.is_empty());
        let file = global.join(PERMISSIONS_FILE).display().to_string();
        let faults = config.faults;
        assert_eq!(faults.len(), named.iter().len(), "{faults:?}");
        for (fault, named) in faults.iter().zip(named) {
            assert!(fault.starts_with(MISTAKE_IN), "{fault}");
            assert!(fault.contains(&file) && fault.contains(named), "{fault}");
        }
    }

    /// Nobody can be sure of it, so it may tighten what would count without it, but
    /// not loosen it.
    #[test_case("bash", "[bash]\ndeny = 5\ndefault = \"allow\"\n", "", None ; "an_allow_goes")]
    #[test_case("bash", "[bash]\ndeny = 5\ndefault = \"deny\"\n", "", Some(DefaultEffect::Deny) ; "a_deny_stays")]
    #[test_case("bash", "default = \"allow\"\n[bash]\ndeny = 5\ndefault = \"prompt\"\n", "", Some(DefaultEffect::Prompt) ; "a_prompt_beats_the_allow_for_all")]
    #[test_case("bash", "default = \"deny\"\n[bash]\ndeny = 5\ndefault = \"prompt\"\n", "", Some(DefaultEffect::Deny) ; "the_deny_for_all_beats_a_prompt")]
    #[test_case("bash", "[bash]\ndefault = \"deny\"\n", "[bash]\ndeny = 5\ndefault = \"prompt\"\n", Some(DefaultEffect::Deny) ; "the_global_deny_beats_a_prompt")]
    #[test_case("github.*", "[mcp.github]\ndefault = \"deny\"\n", "[mcp.github]\ndeny = 5\ndefault = \"prompt\"\n", Some(DefaultEffect::Deny) ; "the_global_deny_of_a_server_beats_a_prompt")]
    #[test_case("github.*", "[mcp.github]\ndeny = 5\ndefault = \"allow\"\n", "", None ; "an_allow_of_a_server_goes")]
    fn the_default_beside_a_wrong_value(
        tool: &str,
        global_content: &str,
        project_content: &str,
        expected: Option<DefaultEffect>,
    ) {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), global_content);
        write_project_permissions(dir.path(), project_content);

        let config = load_permissions_inner(Some(&global), &session_trusted(dir.path()));

        let default = config.tool_defaults.get(&ToolKey::parse(tool).unwrap());
        assert_eq!(default.copied(), expected);
    }

    /// Reloading twice must not list a deny twice, and a default that a file now says
    /// is not loosened by the one from before.
    #[test]
    fn denies_outlast_a_file_that_cannot_be_read() {
        const BROKEN: &str = "[bash\n";
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        let project = session_trusted(dir.path());
        let load = || load_permissions_inner(Some(&global), &project);
        let scopes = |config: &PermissionsConfig| -> Vec<_> {
            let rules = config.rules.iter();
            rules.filter_map(|rule| rule.scope.clone()).collect()
        };
        write_global_permissions(
            dir.path(),
            "default = \"allow\"\n[bash]\ndefault = \"prompt\"\nallow = [\"ls *\"]\ndeny = [\"rm *\"]\n",
        );
        write_project_permissions(
            dir.path(),
            "[bash]\nallow = [\"git *\"]\ndeny = [\"mv *\"]\n",
        );
        let good = load();

        write_project_permissions(dir.path(), BROKEN);
        let mut now = load().keeping_denies_of(good);
        now = load().keeping_denies_of(now);
        assert_eq!(scopes(&now), ["rm *", "ls *", "mv *"]);
        assert_eq!(now.default, DefaultEffect::Allow);

        write_global_permissions(dir.path(), BROKEN);
        write_project_permissions(dir.path(), "[bash]\ndefault = \"deny\"\n");
        now = load().keeping_denies_of(now);
        assert_eq!(scopes(&now), ["rm *", "mv *"]);
        assert_eq!(now.default, DefaultEffect::Prompt);
        let bash = now.tool_defaults.get(&ToolKey::native("bash"));
        assert_eq!(bash, Some(&DefaultEffect::Deny));
    }

    /// A rule that is saved or removed must not take them away, and each of them can be
    /// removed on its own.
    #[test]
    fn denies_of_before_outlast_a_saved_rule_and_can_be_removed() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        let project = session_trusted(dir.path());
        let load = || load_permissions_inner(Some(&global), &project);
        write_global_permissions(
            dir.path(),
            "default = \"deny\"\n[bash]\ndeny = [\"rm *\"]\n[mcp.github]\ndefault = \"deny\"\n",
        );
        let good = load();
        write_global_permissions(dir.path(), "[bash\n");
        let kept = load().keeping_denies_of(good);
        let saved = PermissionRule {
            tool: ToolKey::native("bash"),
            scope: Some("git *".into()),
            effect: Effect::Allow,
        };

        let mut now = kept.with_saved(from_ref(&saved), RuleOrigin::Project);

        assert_eq!(scopes(&now), ["git *", "rm *"]);
        assert_eq!(now.default, DefaultEffect::Deny);
        let every = (DefaultEffect::Deny, RuleOrigin::Global);
        assert_eq!(now.defaults().get(&None), Some(&every));
        let github = ToolKey::parse("github.*").unwrap();
        assert_eq!(now.tool_defaults.get(&github), Some(&DefaultEffect::Deny));
        let denies = now.rule_views().into_iter();
        let denies: Vec<_> = denies.filter(|view| view.rule != saved).collect();
        assert_eq!(denies.len(), 2, "{denies:?}");
        for deny in &denies {
            now = now.without_saved(deny);
        }
        assert_eq!(now.rules, from_ref(&saved));
        assert!(!now.tool_defaults.contains_key(&github));
    }

    /// With the project file broken, what the global one says by now may still be
    /// looser than what held.
    #[test_case("default = \"deny\"\n", "default = \"prompt\"\n" ; "a_prompt_for_a_deny")]
    #[test_case("", "default = \"allow\"\n" ; "an_allow_for_what_no_file_said")]
    fn no_default_is_looser_beside_a_broken_file(before: &str, by_now: &str) {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        let project = session_trusted(dir.path());
        let load = || load_permissions_inner(Some(&global), &project);
        write_global_permissions(dir.path(), before);
        let good = load();
        let held = good.default;

        write_global_permissions(dir.path(), by_now);
        write_project_permissions(dir.path(), "[bash\n");

        assert_eq!(load().keeping_denies_of(good).default, held);
    }

    #[test]
    fn a_fault_is_not_longer_than_a_dialog_can_show() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        let key = "x".repeat(MAX_FAULT_CHARS);
        write_global_permissions(dir.path(), &format!("[bash]\n{key} = 1\n"));

        let config = load_permissions_inner(Some(&global), &session_trusted(dir.path()));

        let shown = config.faults.iter().map(|fault| fault.chars().count());
        assert_eq!(shown.collect::<Vec<_>>(), [MAX_FAULT_CHARS + 1]);
    }

    /// The other file still counts. What the broken one holds may come from a
    /// repository, and is shown on a terminal.
    #[test]
    fn a_file_that_does_not_parse_is_named() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), "[bash]\ndeny = [\"rm *\"]\n");
        write_project_permissions(dir.path(), "[bash \u{1b}[2J\ndeny = [\"mv *\"]\n");

        let config = load_permissions_inner(Some(&global), &untrusted_project(dir.path()));

        assert_eq!(config.rules.len(), 1);
        let [fault] = config.faults.as_slice() else {
            panic!("one file is broken: {:?}", config.faults);
        };
        assert!(fault.starts_with(FILE_SKIPPED), "{fault}");
        assert!(fault.contains(PROJECT_DIR), "{fault}");
        assert!(!fault.contains('\u{1b}'), "{fault:?}");
    }

    /// With the mistake gone the allows beside it would count, and nobody said yes to
    /// that.
    #[test_case("[bash]\nallow = [\"git *\"]\ndeny = \"true\"\n", "bash", "true", Effect::Deny ; "a_deny_beside_a_string")]
    #[test_case("[bash]\nallow = \"ls *\"\n", "bash", "ls *", Effect::Allow ; "an_allow_beside_a_string")]
    #[test_case("[bash]\nallow = [\"ls *\"]\ndeny = 5\n", "bash", "ls *", Effect::Allow ; "an_allow_beside_a_number")]
    #[test_case("[mcp.github]\nallow = [\"search\"]\ndeny = true\n", "github.push", "*", Effect::Deny ; "a_tool_of_a_server")]
    fn neither_an_answer_nor_a_removal_mends_a_section(
        content: &str,
        tool: &str,
        scope: &str,
        effect: Effect,
    ) {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), content);
        let tool = ToolKey::parse(tool).unwrap();
        let target = PermissionTarget::Global;

        let dir_of = Some(global.clone());
        let saved =
            append_permission_rule_with_global(&tool, Some("rm *"), effect, &target, dir_of);
        let dir_of = Some(global.clone());
        let removed =
            remove_permission_rule_with_global(&tool, Some(scope), effect, &target, dir_of);

        assert!(saved.unwrap_err().ends_with(SECTION_IN_DOUBT));
        assert!(removed.unwrap_err().ends_with(SECTION_IN_DOUBT));
        let file = fs::read_to_string(global.join(PERMISSIONS_FILE)).unwrap();
        assert_eq!(file, content);
        let config = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert!(config.rules.iter().all(|rule| rule.effect == Effect::Deny));
    }

    #[test_case("a = 1\nbash = { deny = [\"rm *\"] }", "bash" ; "a_tool")]
    #[test_case("mcp = { github = { deny = [\"push\"] } }", "github.search" ; "a_server")]
    #[test_case("mcp = { github = { deny = [\"push\"] } }", "gitlab.search" ; "a_new_server")]
    fn an_answer_joins_an_inline_table(content: &str, tool: &str) {
        const COMMENT: &str = "# why";
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), &format!("{content} {COMMENT}\n"));
        let project = session_trusted(dir.path());
        let listed = || config_rule_views_inner(Some(&global), &project).unwrap();
        let before = listed();

        append_permission_rule_with_global(
            &ToolKey::parse(tool).unwrap(),
            Some("git *"),
            Effect::Allow,
            &PermissionTarget::Global,
            Some(global.clone()),
        )
        .unwrap();

        let after = listed();
        assert_eq!(after.len(), before.len() + 1);
        for ConfigRuleView { rule, .. } in &before {
            assert!(after.iter().any(|view| view.rule == *rule), "{rule:?}");
        }
        let saved = fs::read_to_string(global.join(PERMISSIONS_FILE)).unwrap();
        assert!(saved.contains(COMMENT), "{saved}");
    }

    /// The list was written after somebody saw a rule for every use of the tool.
    #[test]
    fn removing_a_blanket_rule_leaves_a_list_alone() {
        const LISTED: &str = "[bash]\ndeny = [\"rm *\", \"dd *\"]\n";
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), LISTED);

        let removed = remove_permission_rule_with_global(
            &ToolKey::native("bash"),
            None,
            Effect::Deny,
            &PermissionTarget::Global,
            Some(global.clone()),
        );

        assert_eq!(removed, Ok(false));
        let content = fs::read_to_string(global.join(PERMISSIONS_FILE)).unwrap();
        assert_eq!(content, LISTED);
    }

    /// Or a rule saved and removed at once could still count in here once it left its
    /// file.
    #[test]
    fn a_process_follows_a_file_before_anybody_else_changes_it() {
        const SCOPE: &str = "git *";
        let dir = TempDir::new().unwrap();
        let project = session_trusted(dir.path());
        let path = project.gated_path(GatedFile::Permissions).unwrap();
        let target = PermissionTarget::Project(project);
        let lock = StateDir::resolve().unwrap().path().join(PERMISSION_LOCK);
        let followed = Cell::new(0);
        let follow = |is_there: bool| {
            assert!(matches!(Lock::acquire(&lock), Err(LockError::Held { .. })));
            let content = fs::read_to_string(&path).unwrap();
            assert_eq!(content.contains(SCOPE), is_there, "{content}");
            followed.set(followed.get() + 1);
        };
        let rule = PermissionRule {
            tool: ToolKey::native("bash"),
            scope: Some(SCOPE.into()),
            effect: Effect::Allow,
        };

        append_permission_rules(from_ref(&rule), &target, || follow(true)).unwrap();
        for was_there in [true, false] {
            let gone = || follow(false);
            let removed =
                remove_permission_rule(&rule.tool, Some(SCOPE), rule.effect, &target, gone);
            assert_eq!(removed, Ok(was_there));
        }

        assert_eq!(followed.get(), 3);
    }

    /// Another process holds the lock while it adds a rule.
    #[test]
    fn a_removal_keeps_what_another_process_writes_meanwhile() {
        const GONE: &str = "git *";
        const ADDED: &str = "cargo *";
        let dir = TempDir::new().unwrap();
        write_project_permissions(dir.path(), &format!("[bash]\nallow = [\"{GONE}\"]\n"));
        let project = session_trusted(dir.path());
        let lock = StateDir::resolve().unwrap().path().join(PERMISSION_LOCK);
        let held = Lock::acquire_retrying(&lock).unwrap();

        let target = PermissionTarget::Project(project.clone());
        let removing = thread::spawn(move || {
            let bash = ToolKey::native("bash");
            remove_permission_rule(&bash, Some(GONE), Effect::Allow, &target, || ())
        });
        write_project_permissions(
            dir.path(),
            &format!("[bash]\nallow = [\"{GONE}\", \"{ADDED}\"]\n"),
        );
        drop(held);

        assert_eq!(removing.join().unwrap(), Ok(true));
        let path = project.gated_path(GatedFile::Permissions).unwrap();
        let content = fs::read_to_string(path).unwrap();
        assert!(content.contains(ADDED), "{content}");
        assert!(!content.contains(GONE), "{content}");
    }

    /// The project wins, but not with an `allow`, nor with a looser one beside a mistake.
    #[test_case("[bash]\ndefault = \"allow\"\n", "[bash]\ndefault = \"deny\"\n", RuleOrigin::Project ; "the_project_wins")]
    #[test_case("[bash]\ndefault = \"deny\"\n", "[bash]\ndeny = 5\ndefault = \"prompt\"\n", RuleOrigin::Global ; "beside_a_mistake")]
    fn a_default_is_told_with_the_file_it_counts_from(
        global_bash: &str,
        project_bash: &str,
        origin: RuleOrigin,
    ) {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), &format!("default = \"deny\"\n{global_bash}"));
        write_project_permissions(dir.path(), &format!("default = \"allow\"\n{project_bash}"));

        let config = load_permissions_inner(Some(&global), &session_trusted(dir.path()));

        let every = (None, (DefaultEffect::Deny, RuleOrigin::Global));
        let bash = Some(ToolKey::native("bash"));
        let bash = (bash, (DefaultEffect::Deny, origin));
        assert_eq!(config.defaults(), HashMap::from([every, bash]));
    }

    /// The rules a fresh start would list, or why it cannot read a file.
    fn config_rule_views_inner(
        global_dir: Option<&Path>,
        project_config: &ProjectConfig,
    ) -> Result<Vec<ConfigRuleView>, String> {
        let config = load_permissions_inner(global_dir, project_config);
        if config.is_incomplete {
            return Err(config.faults.concat());
        }
        Ok(config.rule_views())
    }

    fn sorted_views(config: &PermissionsConfig) -> Vec<String> {
        let views = config.rule_views().into_iter();
        let mut views: Vec<_> = views.map(|view| format!("{view:?}")).collect();
        views.sort();
        views
    }

    /// The session goes by the change alone, and still by just what the file says
    /// if nobody else wrote to it.
    #[test_case("[bash]\nallow = [\"git *\", \"ls *\"]\ndeny = true\n" ; "a_tool")]
    #[test_case("[\"*\"]\ndeny = [\"rm *\"]\n" ; "every_tool")]
    #[test_case("[mcp.github]\ndefault = \"deny\"\nallow = [\"search\"]\n" ; "a_server")]
    #[test_case("[mcp.github]\ndeny = [\"*\", \"search\"]\n" ; "a_server_by_a_star")]
    #[test_case("[mcp.github]\ndeny = [\"push\"]\nallow = \"search\"\n" ; "a_string")]
    fn a_rule_that_leaves_its_file_leaves_the_session_alike(content: &str) {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), content);
        let project = session_trusted(dir.path());
        let mut config = load_permissions_inner(Some(&global), &project);
        assert!(!config.rules.is_empty());

        while let Some(view) = config.rule_views().pop() {
            let ConfigRuleView { rule, .. } = &view;
            let removed = remove_permission_rule_with_global(
                &rule.tool,
                rule.scope.as_deref(),
                rule.effect,
                &PermissionTarget::Global,
                Some(global.clone()),
            );
            assert_eq!(removed, Ok(true), "{rule:?}");
            config = config.without_saved(&view);
            let read = load_permissions_inner(Some(&global), &project);
            assert_eq!(sorted_views(&config), sorted_views(&read));
            assert_eq!(config.tool_defaults, read.tool_defaults);
        }
        assert!(config.rules.is_empty(), "{:?}", config.rules);
    }

    /// A session goes by all of an answer or by none of it, and so does its file.
    #[test]
    fn an_answer_with_a_rule_the_file_cannot_take_saves_none() {
        const KEPT: &str = "[bash]\nallow = [\"ls *\"]\n";
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), KEPT);
        let rules = [ToolKey::native("bash"), ToolKey::Wildcard].map(|tool| PermissionRule {
            tool,
            scope: Some("git *".into()),
            effect: Effect::Allow,
        });

        let target = PermissionTarget::Global;
        let saved = append_permission_rules_with_global(&rules, &target, Some(global.clone()));

        assert!(saved.is_err());
        let content = fs::read_to_string(global.join(PERMISSIONS_FILE)).unwrap();
        assert_eq!(content, KEPT);
    }

    /// Saved twice, as by two tabs that both asked for it.
    #[test_case("", "bash" ; "the_first_rule")]
    #[test_case("[bash]\nallow = [\"ls *\"]\n", "bash" ; "one_more_of_a_tool")]
    #[test_case("[mcp.github]\nallow = \"push\" # mine\n", "github.search" ; "one_more_than_a_string")]
    #[test_case("[mcp.github]\ndeny = [\"push\"]\n", "github.search" ; "of_a_server")]
    fn a_saved_answer_counts_as_a_later_start_reads_it(content: &str, tool: &str) {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), content);
        let project = session_trusted(dir.path());
        let first = load_permissions_inner(Some(&global), &project);
        let rule = PermissionRule {
            tool: ToolKey::parse(tool).unwrap(),
            scope: Some("git *".into()),
            effect: Effect::Allow,
        };
        append_permission_rule_with_global(
            &rule.tool,
            rule.scope.as_deref(),
            rule.effect,
            &PermissionTarget::Global,
            Some(global.clone()),
        )
        .unwrap();

        let second = first.with_saved(&[rule.clone(), rule], RuleOrigin::Global);

        let read = load_permissions_inner(Some(&global), &project);
        assert_eq!(sorted_views(&second), sorted_views(&read));
        assert_eq!(second.rules.len(), first.rules.len() + 1);
    }

    fn scopes(config: &PermissionsConfig) -> Vec<&str> {
        let scopes = config.rules.iter().filter_map(|rule| rule.scope.as_deref());
        scopes.collect()
    }

    #[test_case("[bash]\ndeny = [\"new\"]\n", &["new"], false ; "a_changed_file_counts")]
    #[test_case("[bash\n", &["old"], true ; "a_broken_file_counts_as_it_was")]
    fn a_second_read_never_loses_a_rule_to_a_broken_file(
        changed: &str,
        expected: &[&str],
        fails: bool,
    ) {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), "[bash]\ndeny = [\"old\"]\n");
        let project = session_trusted(dir.path());
        let mut first = load_permissions_inner(Some(&global), &project);
        first.yolo = true;

        write_global_permissions(dir.path(), changed);
        let read = first.reread_inner(RuleOrigin::Global, Some(&global), &project);

        assert_eq!(read.is_err(), fails);
        let second = read.unwrap_or(first);
        assert_eq!(scopes(&second), expected);
        assert!(second.yolo);
    }

    #[test_case("[bash]\ndeny = [\"new\"]\nallow = [\"all\"]\n" ; "a_changed_file")]
    #[test_case("[bash\n" ; "a_broken_file")]
    fn a_second_read_leaves_the_file_of_an_untrusted_project_alone(changed: &str) {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_project_permissions(dir.path(), "[bash]\ndeny = [\"old\"]\n");
        let project = untrusted_project(dir.path());
        let first = load_permissions_inner(Some(&global), &project);

        write_project_permissions(dir.path(), changed);
        let read = first.reread_inner(RuleOrigin::Project, Some(&global), &project);

        let second = read.unwrap();
        assert_eq!(scopes(&second), ["old"]);
        assert_eq!(second.rule_views().len(), 1);
    }

    /// It came with a `git pull` since the user trusted the folder.
    #[test]
    fn a_second_read_takes_no_file_the_trust_answer_never_named() {
        const ALLOWED: &str = "curl *";
        let (dir, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let storage = StateDir::from_path(state.path().to_path_buf());
        let folder = CanonicalFolder::resolve(dir.path()).unwrap();
        project::grant(&storage, &TrustQuestion::for_folder(&folder)).unwrap();
        let project = project::resolve(&storage, dir.path(), TrustMode::Consult).project_config;
        assert!(project.is_trusted());
        let first = load_permissions_inner(None, &project);

        write_project_permissions(dir.path(), &format!("[bash]\nallow = [\"{ALLOWED}\"]\n"));
        let reread = |config: &PermissionsConfig| {
            let read = config.reread_inner(RuleOrigin::Project, None, &project);
            read.unwrap()
        };
        let second = reread(&first);
        assert!(second.rules.is_empty(), "{:?}", second.rules);

        project::grant(&storage, &TrustQuestion::for_folder(&folder)).unwrap();
        assert_eq!(scopes(&reread(&second)), [ALLOWED]);
    }

    #[test]
    fn remove_mcp_server_rule_clears_default_and_star() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(
            dir.path(),
            "[mcp.deepwiki]\ndefault = \"deny\"\nallow = [\"search\", \"*\"]\n",
        );

        let removed = remove_permission_rule_with_global(
            &ToolKey::parse("deepwiki.*").unwrap(),
            None,
            Effect::Deny,
            &PermissionTarget::Global,
            Some(global.clone()),
        )
        .unwrap();

        assert!(removed);
        let content = fs::read_to_string(global.join(PERMISSIONS_FILE)).unwrap();
        assert!(!content.contains("default"));
        assert!(content.contains("search"));
        assert!(content.contains("\"*\""));
    }

    #[test]
    fn remove_permission_rule_clears_a_hand_written_wildcard() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(
            dir.path(),
            "[\"*\"]\nallow = [\"cargo *\", \"git *\"]\ndeny = true\n",
        );

        let removed = remove_permission_rule_with_global(
            &ToolKey::Wildcard,
            Some("cargo *"),
            Effect::Allow,
            &PermissionTarget::Global,
            Some(global.clone()),
        )
        .unwrap();

        assert!(removed);
        let content = fs::read_to_string(global.join(PERMISSIONS_FILE)).unwrap();
        assert!(!content.contains("cargo *"));
        assert!(content.contains("git *"));

        let removed = remove_permission_rule_with_global(
            &ToolKey::Wildcard,
            None,
            Effect::Deny,
            &PermissionTarget::Global,
            Some(global.clone()),
        )
        .unwrap();

        assert!(removed);
        let content = fs::read_to_string(global.join(PERMISSIONS_FILE)).unwrap();
        assert!(!content.contains("deny"));
        assert!(content.contains("git *"));
    }

    #[test]
    fn removing_a_project_rule_requires_trust() {
        let dir = TempDir::new().unwrap();
        write_project_permissions(dir.path(), "[bash]\ndeny = [\"rm -rf *\"]\n");
        let project = untrusted_project(dir.path());

        let result = remove_permission_rule_with_global(
            &ToolKey::native("bash"),
            Some("rm -rf *"),
            Effect::Deny,
            &PermissionTarget::Project(project),
            None,
        );

        assert_eq!(result, Err(UNTRUSTED_PROJECT_WRITE.to_string()));
    }

    #[test]
    fn config_rule_views_tag_the_file_they_came_from() {
        const ALLOW_SCOPE: &str = "git *";
        const DENY_SCOPE: &str = "rm -rf *";
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(
            dir.path(),
            &format!("[bash]\nallow = [\"{ALLOW_SCOPE}\"]\n"),
        );
        write_project_permissions(dir.path(), &format!("[bash]\ndeny = [\"{DENY_SCOPE}\"]\n"));

        let views = config_rule_views_inner(Some(&global), &session_trusted(dir.path())).unwrap();

        assert_eq!(views.len(), 2);
        assert!(views.iter().any(|v| v.origin == RuleOrigin::Global
            && v.rule.effect == Effect::Allow
            && v.rule.scope.as_deref() == Some(ALLOW_SCOPE)));
        assert!(views.iter().any(|v| v.origin == RuleOrigin::Project
            && v.rule.effect == Effect::Deny
            && v.rule.scope.as_deref() == Some(DENY_SCOPE)));
    }

    #[test]
    fn untrusted_project_views_hide_allow_rules() {
        const ALLOW_SCOPE: &str = "git *";
        const DENY_SCOPE: &str = "rm -rf *";
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_project_permissions(
            dir.path(),
            &format!("[bash]\nallow = [\"{ALLOW_SCOPE}\"]\ndeny = [\"{DENY_SCOPE}\"]\n"),
        );

        let views = config_rule_views_inner(Some(&global), &untrusted_project(dir.path())).unwrap();

        assert!(
            views
                .iter()
                .all(|v| v.origin != RuleOrigin::Project || v.rule.effect == Effect::Deny)
        );
        assert!(
            views
                .iter()
                .any(|v| v.rule.scope.as_deref() == Some(DENY_SCOPE))
        );
    }

    /// A project may not widen a default, so `build_permissions` drops a
    /// project `default = "allow"` and the viewer must not promise it either.
    #[test]
    fn views_leave_out_rules_maki_does_not_enforce() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), "[mcp.deepwiki]\ndefault = \"allow\"\n");
        write_project_permissions(dir.path(), "[mcp.github]\ndefault = \"allow\"\n");
        let project = session_trusted(dir.path());

        let views = config_rule_views_inner(Some(&global), &project).unwrap();
        let enforced = load_permissions_inner(Some(&global), &project);

        assert!(views.iter().any(|v| v.origin == RuleOrigin::Global));
        assert!(!views.iter().any(|v| v.origin == RuleOrigin::Project));
        assert!(
            enforced
                .tool_defaults
                .contains_key(&ToolKey::parse("deepwiki.*").unwrap())
        );
        assert!(
            !enforced
                .tool_defaults
                .contains_key(&ToolKey::parse("github.*").unwrap())
        );
    }

    #[test]
    fn config_rule_views_report_a_broken_file() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), "[bash\nallow = [\"git *\"]\n");

        let result = config_rule_views_inner(Some(&global), &session_trusted(dir.path()));

        assert!(result.is_err());
    }

    #[test]
    fn env_file_precedence() {
        const GLOBAL_ONLY: &str = "TEST_MAKI_GLOBAL_ONLY";
        const PROJECT_ONLY: &str = "TEST_MAKI_PROJECT_ONLY";
        const PROJECT_SHADOWS: &str = "TEST_MAKI_PROJECT_SHADOWS";
        const PROCESS_WINS: &str = "TEST_MAKI_PROCESS_WINS";

        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        fs::create_dir_all(&global).unwrap();
        fs::write(
            global.join(".env"),
            format!("{GLOBAL_ONLY}=global\n{PROJECT_SHADOWS}=global\n{PROCESS_WINS}=global"),
        )
        .unwrap();

        let maki_dir = dir.path().join(".maki");
        fs::create_dir_all(&maki_dir).unwrap();
        fs::write(
            maki_dir.join(".env"),
            format!("{PROJECT_ONLY}=project\n{PROJECT_SHADOWS}=project\n{PROCESS_WINS}=project"),
        )
        .unwrap();

        // SAFETY: see the note on environment variables at the top of this module.
        unsafe {
            std::env::remove_var(GLOBAL_ONLY);
            std::env::remove_var(PROJECT_ONLY);
            std::env::remove_var(PROJECT_SHADOWS);
            std::env::set_var(PROCESS_WINS, "process");
        }

        load_env_files_with_global(Some(&global.join(ENV_FILE)), &untrusted_project(dir.path()));

        assert_eq!(std::env::var(GLOBAL_ONLY).unwrap(), "global");
        assert!(std::env::var_os(PROJECT_ONLY).is_none());
        assert_eq!(std::env::var(PROJECT_SHADOWS).unwrap(), "global");
        assert_eq!(std::env::var(PROCESS_WINS).unwrap(), "process");

        // SAFETY: see the note on environment variables at the top of this module.
        unsafe {
            std::env::remove_var(GLOBAL_ONLY);
            std::env::remove_var(PROJECT_ONLY);
            std::env::remove_var(PROJECT_SHADOWS);
            std::env::set_var(PROCESS_WINS, "process");
        }

        load_env_files_with_global(
            Some(&global.join(ENV_FILE)),
            &untrusted_project(dir.path()).with_trust(true),
        );

        assert_eq!(std::env::var(GLOBAL_ONLY).unwrap(), "global");
        assert_eq!(std::env::var(PROJECT_ONLY).unwrap(), "project");
        assert_eq!(std::env::var(PROJECT_SHADOWS).unwrap(), "project");
        assert_eq!(std::env::var(PROCESS_WINS).unwrap(), "process");

        // SAFETY: see the note on environment variables at the top of this module.
        unsafe {
            std::env::remove_var(GLOBAL_ONLY);
            std::env::remove_var(PROJECT_ONLY);
            std::env::remove_var(PROJECT_SHADOWS);
            std::env::remove_var(PROCESS_WINS);
        }
    }

    #[test]
    fn merge_plugins_overlay_wins_per_key() {
        let mut base: RawConfig = toml::from_str(
            "[plugins.index]\nenabled = true\n\
             [plugins.websearch]\nenabled = true\n\
             [plugins.grep]\nenabled = true\nsearch_result_limit = 200\nmax_line_bytes = 900\n",
        )
        .unwrap();
        let overlay: RawConfig = toml::from_str(
            "[plugins.websearch]\nenabled = false\n\
             [plugins.alpha_tool]\nenabled = true\n\
             [plugins.grep]\nsearch_result_limit = 50\n",
        )
        .unwrap();

        base.merge(overlay);
        assert_eq!(
            base.plugins["index"].enabled,
            Some(true),
            "base-only key preserved"
        );
        assert_eq!(
            base.plugins["websearch"].enabled,
            Some(false),
            "overlay replaces"
        );
        assert_eq!(
            base.plugins["alpha_tool"].enabled,
            Some(true),
            "overlay-only key added"
        );
        let grep = &base.plugins["grep"];
        assert_eq!(
            grep.enabled,
            Some(true),
            "enabled preserved when overlay omits it"
        );
        assert_eq!(
            grep.opts["search_result_limit"],
            serde_json::json!(50),
            "overlay opt wins"
        );
        assert_eq!(
            grep.opts["max_line_bytes"],
            serde_json::json!(900),
            "base opt preserved"
        );
    }

    #[test_case(-1 => ThinkingLines::Never ; "minus_one_never_collapses")]
    #[test_case(0 => ThinkingLines::Tail(0) ; "zero_is_header_only")]
    #[test_case(5 => ThinkingLines::Tail(5) ; "positive_is_a_row_count")]
    fn thinking_lines_deserializes(value: i64) -> ThinkingLines {
        let raw: RawConfig = toml::from_str(&format!("[ui]\nthinking_lines = {value}\n")).unwrap();
        raw.into_config(&[]).unwrap().ui.thinking_lines
    }

    #[test]
    fn thinking_lines_rejects_below_minus_one() {
        let err = toml::from_str::<RawConfig>("[ui]\nthinking_lines = -2\n").unwrap_err();
        assert!(err.to_string().contains(THINKING_LINES_RANGE), "got: {err}");
    }

    #[test]
    fn transparent_background_defaults_false_and_deserializes() {
        let raw: RawConfig = toml::from_str("").unwrap();
        assert!(!raw.into_config(&[]).unwrap().ui.transparent_background);

        let raw: RawConfig = toml::from_str("[ui]\ntransparent_background = true\n").unwrap();
        assert_eq!(raw.ui.transparent_background, Some(true));
    }

    #[test]
    fn max_input_lines_defaults_and_deserializes() {
        let raw: RawConfig = toml::from_str("").unwrap();
        let config = raw.into_config(&[]).unwrap();
        assert_eq!(config.ui.max_input_lines, DEFAULT_MAX_INPUT_LINES);

        let raw: RawConfig = toml::from_str("[ui]\nmax_input_lines = 5\n").unwrap();
        assert_eq!(raw.ui.max_input_lines.unwrap(), 5);
    }

    #[test_case("[ui]\nsplash_animaton = true\n" ; "top_level_typo")]
    #[test_case("agent = { bash_timeout_secs = 60 }\n" ; "moved_bash_timeout")]
    #[test_case("agent = { search_result_limit = 50 }\n" ; "moved_search_limit")]
    #[test_case("[index]\nmax_file_size_mb = 4\n" ; "removed_index_section")]
    #[test_case("[telemetry]\nmetrics_export_timeout_ms = 5000\n" ; "removed_telemetry_timeout")]
    fn deny_unknown_fields_rejects(toml_str: &str) {
        let result: Result<RawConfig, _> = toml::from_str(toml_str);
        assert!(
            result.is_err(),
            "unknown field should be rejected: {toml_str}"
        );
    }

    #[test]
    fn deny_unknown_fields_accepts_valid_plugins() {
        const VALID: &str =
            "[plugins.bash]\nenabled = true\n[plugins.websearch]\nenabled = false\n";
        let result: Result<RawConfig, _> = toml::from_str(VALID);
        assert!(
            result.is_ok(),
            "valid plugins section should parse: {:?}",
            result.err()
        );
    }

    #[test]
    fn plugin_extra_keys_parse_into_opts() {
        let raw: RawConfig =
            toml::from_str("[plugins.bash]\nenabled = true\ntimeout_secs = 180\n").unwrap();
        let bash = &raw.plugins["bash"];
        assert_eq!(bash.enabled, Some(true));
        assert_eq!(bash.opts["timeout_secs"], serde_json::json!(180));
    }

    #[test]
    fn into_config_wires_plugin_names_and_opts() {
        let raw: RawConfig = toml::from_str(
            "[plugins.bash]\ntimeout_secs = 180\n[plugins.websearch]\nenabled = false\n",
        )
        .unwrap();
        let config = raw.into_config(&[]).unwrap();
        assert!(config.plugins.names.iter().any(|name| name == "bash"));
        assert!(!config.plugins.names.iter().any(|name| name == "websearch"));
        assert!(
            config.plugins.names.iter().any(|name| name == "index"),
            "untouched builtin stays"
        );
        assert_eq!(
            config.plugins.opts["bash"]["timeout_secs"],
            serde_json::json!(180)
        );
        assert!(
            !config.plugins.opts.contains_key("websearch"),
            "enabled-only tables produce no opts"
        );
    }

    #[test]
    fn from_plugins_default() {
        let plugins = PluginsConfig::from_plugins(HashMap::new());
        let expected: Vec<String> = DEFAULT_BUILTINS.iter().map(|s| s.to_string()).collect();
        assert_eq!(plugins.names, expected);
        assert!(plugins.enabled);
    }

    #[test]
    fn from_plugins_enable_disable_and_sort() {
        let mut entries = HashMap::new();
        entries.insert("websearch".to_string(), plugin_enabled(false));
        entries.insert("zeta".to_string(), plugin_enabled(true));
        entries.insert("alpha".to_string(), plugin_enabled(true));
        entries.insert("custom_tool".to_string(), PluginFileConfig::default());

        let plugins = PluginsConfig::from_plugins(entries);
        assert!(
            !plugins.names.iter().any(|name| name == "websearch"),
            "disabled builtin removed"
        );
        assert!(
            plugins.names.iter().any(|name| name == "index"),
            "untouched builtin stays"
        );
        assert!(
            plugins.names.iter().any(|name| name == "bash"),
            "bash is a default builtin"
        );
        assert!(
            !plugins.names.iter().any(|name| name == "custom_tool"),
            "enabled=None non-default ignored"
        );

        let extras: Vec<_> = plugins
            .names
            .iter()
            .filter(|t| !DEFAULT_BUILTINS.contains(&t.as_str()))
            .cloned()
            .collect();
        assert_eq!(
            extras,
            vec!["alpha", "zeta"],
            "extras sorted alphabetically"
        );
    }

    #[test]
    fn merge_tool_output_lines_field_level_overlay() {
        let mut base = RawConfig {
            ui: UiFileConfig {
                tool_output_lines: Some(ToolOutputLinesFile {
                    bash: Some(50),
                    read: Some(30),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let overlay = RawConfig {
            ui: UiFileConfig {
                tool_output_lines: Some(ToolOutputLinesFile {
                    bash: Some(100),
                    grep: Some(15),
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        base.merge(overlay);
        let tol = base.ui.tool_output_lines.as_ref().unwrap();
        assert_eq!(tol.bash, Some(100), "overlay wins");
        assert_eq!(tol.read, Some(30), "base preserved");
        assert_eq!(tol.grep, Some(15), "overlay added");
    }

    #[test]
    fn default_builtins_sorted() {
        for pair in DEFAULT_BUILTINS.windows(2) {
            assert!(
                pair[0] < pair[1],
                "DEFAULT_BUILTINS not sorted: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    #[test_case("enabled = false" ; "enabled_false")]
    #[test_case("search_result_limit = 50" ; "opts_only")]
    fn unknown_plugin_name_errors(body: &str) {
        let raw: RawConfig = toml::from_str(&format!("[plugins.gerp]\n{body}\n")).unwrap();
        let Err(err) = raw.into_config(&[]) else {
            panic!("plugins.gerp should be rejected");
        };
        let msg = err.to_string();
        assert!(
            msg.contains("named \"gerp\"") && msg.contains("grep"),
            "error should name the typo and list what is available, got: {msg}"
        );
    }

    #[test]
    fn known_package_name_is_accepted() {
        let raw: RawConfig = toml::from_str("[plugins.my_pack]\nenabled = true\n").unwrap();
        let config = raw
            .into_config(&["my_pack".to_owned()])
            .expect("an installed package should be configurable");
        assert!(config.plugins.packages.contains(&"my_pack".to_owned()));
    }

    #[test]
    fn known_package_can_be_disabled() {
        let raw: RawConfig = toml::from_str("[plugins.my_pack]\nenabled = false\n").unwrap();
        let config = raw.into_config(&["my_pack".to_owned()]).unwrap();
        assert!(!config.plugins.packages.contains(&"my_pack".to_owned()));
    }

    #[test]
    fn packages_are_not_mixed_into_builtin_names() {
        let config = RawConfig::default()
            .into_config(&["my_pack".to_owned()])
            .unwrap();
        assert!(!config.plugins.names.contains(&"my_pack".to_owned()));
        assert!(config.plugins.packages.contains(&"my_pack".to_owned()));
        assert!(
            config
                .plugins
                .names
                .iter()
                .all(|n| DEFAULT_BUILTINS.contains(&n.as_str())),
            "names must hold only bundled plugins"
        );
    }

    #[test_case("grep", &[] ; "builtin")]
    #[test_case("my_pack", &["my_pack".to_owned()] ; "package")]
    fn disabling_a_plugin_leaves_its_tool_name_free(name: &str, packages: &[String]) {
        let raw: RawConfig =
            toml::from_str(&format!("[plugins.{name}]\nenabled = false\n")).unwrap();
        let config = raw.into_config(packages).unwrap();
        assert!(
            config.agent.disabled_tools.is_empty(),
            "a disabled plugin never registers, so nothing may filter its name away"
        );
    }

    #[test]
    fn unknown_name_still_rejected_when_packages_exist() {
        let raw: RawConfig = toml::from_str("[plugins.gerp]\nenabled = true\n").unwrap();
        let Err(err) = raw.into_config(&["my_pack".to_owned()]) else {
            panic!("gerp is neither a builtin nor an installed package");
        };
        let msg = err.to_string();
        assert!(
            msg.contains("my_pack"),
            "should list packages too, got: {msg}"
        );
    }

    #[test]
    fn disabled_plugin_keeps_opts_but_not_load_entry() {
        let raw: RawConfig =
            toml::from_str("[plugins.bash]\nenabled = false\ntimeout_secs = 180\n").unwrap();
        let config = raw.into_config(&[]).unwrap();
        assert!(!config.plugins.names.iter().any(|name| name == "bash"));
        assert_eq!(
            config.plugins.opts["bash"]["timeout_secs"],
            serde_json::json!(180),
            "opts survive for when the plugin is re-enabled"
        );
    }

    #[test]
    fn edit_sub_tool_toggles_flow_as_edit_opts() {
        let raw: RawConfig =
            toml::from_str("[plugins.edit]\nmultiedit = false\nedit_lines = true\n").unwrap();
        let config = raw.into_config(&[]).unwrap();
        assert_eq!(
            config.plugins.opts["edit"]["multiedit"],
            serde_json::json!(false)
        );
        assert_eq!(
            config.plugins.opts["edit"]["edit_lines"],
            serde_json::json!(true)
        );
        assert!(config.agent.disabled_tools.is_empty());
    }

    #[test]
    fn permissions_mcp_per_tool_allow() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(
            dir.path(),
            "[mcp.deepwiki]\nallow = [\"search\", \"fetch\"]\n",
        );
        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert_eq!(perms.rules.len(), 2);
        assert!(perms.rules.iter().any(|r| r.tool
            == ToolKey::McpTool {
                server: "deepwiki".into(),
                tool: "search".into()
            }
            && r.effect == Effect::Allow));
        assert!(perms.rules.iter().any(|r| r.tool
            == ToolKey::McpTool {
                server: "deepwiki".into(),
                tool: "fetch".into()
            }
            && r.effect == Effect::Allow));
    }

    #[test]
    fn permissions_mcp_deny_rules() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), "[mcp.github]\ndeny = [\"admin_delete\"]\n");
        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert_eq!(perms.rules.len(), 1);
        assert_eq!(
            perms.rules[0].tool,
            ToolKey::McpTool {
                server: "github".into(),
                tool: "admin_delete".into()
            }
        );
        assert_eq!(perms.rules[0].effect, Effect::Deny);
    }

    #[test]
    fn permissions_mcp_dotted_tool_name_rejected() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), "[mcp.myserver]\nallow = [\"web.search\"]\n");
        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert_eq!(perms.rules.len(), 0, "dotted tool name should be rejected");
    }

    #[test]
    fn permissions_mcp_default_allow() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(
            dir.path(),
            "default = \"deny\"\n\n[mcp.exa]\ndefault = \"allow\"\n",
        );
        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert_eq!(
            perms.tool_defaults.get(&ToolKey::McpServer {
                server: "exa".into()
            }),
            Some(&DefaultEffect::Allow),
            "MCP server default should be extracted"
        );
    }

    #[test]
    fn permissions_mcp_default_prompt() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(
            dir.path(),
            "[mcp.exa]\ndefault = \"prompt\"\nallow = [\"search\"]\n",
        );
        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert_eq!(
            perms.tool_defaults.get(&ToolKey::McpServer {
                server: "exa".into()
            }),
            Some(&DefaultEffect::Prompt),
            "MCP server default = prompt should be extracted"
        );
        assert_eq!(perms.rules.len(), 1);
        assert_eq!(
            perms.rules[0].tool,
            ToolKey::McpTool {
                server: "exa".into(),
                tool: "search".into()
            }
        );
    }

    #[test]
    fn empty_tool_key_sections_ignored() {
        let dir = TempDir::new().unwrap();
        let global = global_config_dir(dir.path());
        write_global_permissions(dir.path(), "[\"\"]\ndefault = \"allow\"\nallow = [\"x\"]\n");
        let perms = load_permissions_inner(Some(&global), &session_trusted(dir.path()));
        assert!(perms.rules.is_empty());
        assert!(perms.tool_defaults.is_empty());
    }

    // Setting an environment variable is only sound while no other thread
    // reads the environment at the same time, and the test runner is what
    // holds that up: `just test` runs `cargo nextest`, which gives every test
    // its own process. Under plain `cargo test` these tests share one process
    // with every other test and the invariant is gone, so the unique variable
    // names below help but do not make it safe.

    #[test]
    fn expand_env_literal_text_passes_through() {
        assert_eq!(expand_env("plain value").as_deref(), Ok("plain value"));
    }

    #[test]
    fn expand_env_expands_whole_value_var() {
        // SAFETY: see the note on environment variables at the top of this module.
        unsafe { std::env::set_var("MAKI_TEST_HDR_WHOLE_71535", "secret") };
        assert_eq!(
            expand_env("${MAKI_TEST_HDR_WHOLE_71535}").as_deref(),
            Ok("secret")
        );
    }

    #[test]
    fn expand_env_expands_mid_string_var() {
        // SAFETY: see the note on environment variables at the top of this module.
        unsafe { std::env::set_var("MAKI_TEST_HDR_MID_71535", "tok") };
        assert_eq!(
            expand_env("Bearer ${MAKI_TEST_HDR_MID_71535}!").as_deref(),
            Ok("Bearer tok!")
        );
    }

    #[test]
    fn expand_env_expands_multiple_vars() {
        // SAFETY: see the note on environment variables at the top of this module.
        unsafe { std::env::set_var("MAKI_TEST_HDR_A_71535", "a") };
        // SAFETY: see the note on environment variables at the top of this module.
        unsafe { std::env::set_var("MAKI_TEST_HDR_B_71535", "b") };
        assert_eq!(
            expand_env("${MAKI_TEST_HDR_A_71535}-${MAKI_TEST_HDR_B_71535}").as_deref(),
            Ok("a-b")
        );
    }

    #[test]
    fn expand_env_unset_var_names_the_variable() {
        assert_eq!(
            expand_env("Bearer ${MAKI_TEST_HDR_UNSET_71535}"),
            Err("MAKI_TEST_HDR_UNSET_71535".to_string())
        );
    }

    #[test]
    fn expand_env_unterminated_brace_passes_through() {
        assert_eq!(
            expand_env("x ${NOT_CLOSED").as_deref(),
            Ok("x ${NOT_CLOSED")
        );
    }

    #[test_case("plain value", &[] ; "no_refs")]
    #[test_case("Bearer ${A}-${B}!", &["A", "B"] ; "every_ref")]
    #[test_case("${A} ${NOT_CLOSED", &["A"] ; "unterminated_skipped")]
    fn env_var_refs_names(value: &str, expected: &[&str]) {
        assert_eq!(env_var_refs(value).collect::<Vec<_>>(), expected);
    }

    #[test]
    fn expand_env_empty_var_is_treated_as_unset() {
        // SAFETY: see the note on environment variables at the top of this module.
        unsafe { std::env::set_var("MAKI_TEST_HDR_EMPTY_71535", "") };
        assert_eq!(
            expand_env("Bearer ${MAKI_TEST_HDR_EMPTY_71535}"),
            Err("MAKI_TEST_HDR_EMPTY_71535".to_string())
        );
    }
}
