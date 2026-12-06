//! Shared plumbing for tools. The registry itself lives in `registry.rs` and the
//! call deadline in `deadline.rs`; this file holds the helpers every tool leans on:
//! `ToolFilter` to enable/disable per caller, the walker that skips `.git`,
//! and `sanitize_tool_input` which patches up small JSON mistakes models make (stray
//! quotes, camelCase keys, extra wrappers). Plan mode rejects writes to
//! anything but the plan file before they reach the tool.

mod deadline;
mod file_access;
pub mod grep;
pub mod hook;
pub mod interpreter_bridge;
pub mod registry;
pub mod schema;

use crate::Envelope;
pub use deadline::Deadline;
pub use file_access::{FileAccess, FileKey};
pub use hook::{Authority, HookCall, HookStage, ToolHook, Verdict};
pub use registry::{
    BoxFuture, ExecFuture, HeaderFuture, HeaderResult, MovedCall, MovedLand, ParseError,
    PermissionScopes, RegisteredTool, RegistryError, Tool, ToolAudience, ToolExecResult,
    ToolInvocation, ToolReach, ToolRegistry, ToolSource,
};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::mpsc::unbounded_channel;

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};

use ignore::WalkBuilder;
use jiff::fmt::friendly::{Designator, Spacing, SpanPrinter};
use maki_config::ProjectConfig;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::agent::{CallInstructions, LoadedInstructions, default_instruction_files};
use crate::call_scope::CallScope;
use crate::cancel::{CancelMap, CancelToken};
use crate::live_session::SessionMailbox;
use crate::mcp::McpSession;
use crate::permissions::PermissionManager;
use crate::prompt::ResolvedPrompts;
use crate::{AgentConfig, AgentMode, EventSender, RunLedger, SharedBuf};
use maki_config::{ModelPolicy, ToolOutputLines};
use maki_providers::Model;
use maki_providers::RequestOptions;
use maki_providers::provider::Provider;
use maki_storage::id::{MakiId, SessionRef};

pub(crate) const TOOL_NAME_FIELD: &str = "name";
const COMPACT_DURATION: SpanPrinter = SpanPrinter::new()
    .designator(Designator::Compact)
    .spacing(Spacing::None);
const COMPACT_DURATION_UNITS: [char; 3] = ['h', 'm', 's'];
const TIMEOUT_SUFFIX: &str = " timeout";
/// What `maki.task` calls the session's own chat.
pub const MAIN_TASK_ID: &str = "main";

/// Who made a tool call. A resumed session rebuilds its state from the `ToolUse`
/// blocks in history, and those hold the model's own calls only, so a nested
/// call must never change what the next request carries.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CallOrigin {
    /// Emitted by the model and recorded in history under its own id.
    Model,
    /// Made on the model's behalf and invisible to history: batch children,
    /// `code_execution` scripts, Lua `call_tool`.
    Nested,
}

impl CallOrigin {
    pub fn is_model(self) -> bool {
        matches!(self, Self::Model)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Nested => "nested",
        }
    }
}

/// Result presentation, independent of tool visibility and history ownership.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolOutputMode {
    #[default]
    Full,
    Compact,
}

impl ToolOutputMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Compact => "compact",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "full" => Some(Self::Full),
            "compact" => Some(Self::Compact),
            _ => None,
        }
    }
}

pub struct DescriptionContext<'a> {
    pub filter: &'a ToolFilter,
    pub audience: ToolAudience,
    pub workflow: bool,
    /// Whether the session being described can reach MCP tools.
    pub mcp: bool,
}

#[derive(Debug, Clone, Default)]
pub enum ToolFilter {
    #[default]
    All,
    Only(Vec<String>),
    AllExcept(Vec<String>),
}

impl ToolFilter {
    pub fn matches(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Only(allowed) => allowed.iter().any(|n| n == name),
            Self::AllExcept(blocked) => !blocked.iter().any(|n| n == name),
        }
    }

    pub fn excluding(self, names: &[&str]) -> Self {
        if names.is_empty() {
            return self;
        }
        match self {
            Self::All => Self::AllExcept(names.iter().map(|s| (*s).to_owned()).collect()),
            Self::Only(allowed) => Self::Only(
                allowed
                    .into_iter()
                    .filter(|n| !names.iter().any(|x| *x == n))
                    .collect(),
            ),
            Self::AllExcept(mut blocked) => {
                for &n in names {
                    if !blocked.iter().any(|b| b == n) {
                        blocked.push(n.to_owned());
                    }
                }
                Self::AllExcept(blocked)
            }
        }
    }

    pub fn from_config(config: &AgentConfig, model: &Model, extra_exclude: &[&str]) -> Self {
        let base = if config.allowed_tools.is_empty() {
            Self::All
        } else {
            Self::Only(
                config
                    .allowed_tools
                    .iter()
                    .filter(|s| is_builtin_tool(s))
                    .cloned()
                    .collect(),
            )
        };
        let mut exclude: Vec<&str> = extra_exclude.to_vec();
        exclude.extend(capability_exclusions(model));
        exclude.extend(config.disabled_tools.iter().map(|s| s.as_str()));
        base.excluding(&exclude)
    }
}

/// The tool array one run sends to the model, paired with the filter that
/// produced it. A run context carries the pair, never a loose array, so the
/// names dispatch offers in-process (`tool_dispatch::callable`, and through it
/// the `code_execution` sandbox) cannot drift from what the model was shown.
#[derive(Clone)]
pub struct RequestTools {
    definitions: Value,
    filter: Arc<ToolFilter>,
}

impl Default for RequestTools {
    fn default() -> Self {
        Self {
            definitions: Value::Array(Vec::new()),
            filter: Arc::default(),
        }
    }
}

impl RequestTools {
    /// The one place a run's tool array is built. Host exclusions (a client
    /// that cannot service `question`) go through here and nowhere else, so
    /// the array and the filter always agree on them.
    pub async fn build(
        registry: &ToolRegistry,
        vars: &crate::template::Vars,
        model: &Model,
        config: &AgentConfig,
        excluded: &[&str],
        workflow: bool,
        mcp: bool,
    ) -> Self {
        Self::build_with_background(registry, vars, model, config, excluded, workflow, mcp, true)
            .await
    }

    /// [`Self::build`] for a session whose `background` is known: when it is
    /// off, tools and parameters that only exist to move a call to the
    /// background stay out of the array for the whole session.
    #[allow(clippy::too_many_arguments)]
    pub async fn build_with_background(
        registry: &ToolRegistry,
        vars: &crate::template::Vars,
        model: &Model,
        config: &AgentConfig,
        excluded: &[&str],
        workflow: bool,
        mcp: bool,
        background: bool,
    ) -> Self {
        let filter = ToolFilter::from_config(config, model, excluded);
        let ctx = DescriptionContext {
            filter: &filter,
            audience: ToolAudience::MAIN,
            workflow,
            mcp,
        };
        let definitions = registry
            .described_definitions(vars, &ctx, model.supports_tool_examples(), background)
            .await;
        Self {
            definitions,
            filter: Arc::new(filter),
        }
    }

    /// For an array the host built itself, like a Lua subagent publishing what
    /// its caller picked. The filter is read back off that array, so the names
    /// the model was shown and the names a script may reach are one set, and
    /// the caller's `only`/`except` never has to be passed twice. MCP names are
    /// never matched against this filter and stay reachable.
    ///
    /// An array nobody can read a name out of says nothing about intent, so it
    /// falls back to the config's filter instead of an `Only` of nothing that
    /// would leave the session unable to do anything. An array that is
    /// genuinely empty is an answer, and is kept as one.
    pub fn assembled(definitions: Value, config: &AgentConfig, model: &Model) -> Self {
        let published: Option<Vec<String>> = definitions.as_array().and_then(|defs| {
            let names: Vec<String> = defs
                .iter()
                .filter_map(|def| def[TOOL_NAME_FIELD].as_str().map(str::to_owned))
                .collect();
            (defs.is_empty() || !names.is_empty()).then_some(names)
        });
        let filter = published.map_or_else(
            || ToolFilter::from_config(config, model, &[]),
            ToolFilter::Only,
        );
        Self {
            definitions,
            filter: Arc::new(filter),
        }
    }

    pub fn definitions(&self) -> &Value {
        &self.definitions
    }

    pub fn filter(&self) -> &Arc<ToolFilter> {
        &self.filter
    }
}

/// One gate for every definitions builder (main loop, headless, Lua): a model
/// without vision never learns `view_image` exists.
pub fn capability_exclusions(model: &Model) -> &'static [&'static str] {
    if model.supports_vision() {
        &[]
    } else {
        &[VIEW_IMAGE_TOOL_NAME]
    }
}

/// A tool is enabled unless named in `disabled_tools` (config, or the raw
/// list a Lua caller holds, e.g. `maki.api.get_tools`).
pub fn is_tool_enabled(disabled_tools: &[String], name: &str) -> bool {
    !disabled_tools.iter().any(|s| s == name)
}

pub const BASH_TOOL_NAME: &str = "bash";
pub const CODE_EXECUTION_TOOL_NAME: &str = "code_execution";
pub const EDIT_TOOL_NAME: &str = "edit";
pub const GLOB_TOOL_NAME: &str = "glob";
pub const GREP_TOOL_NAME: &str = "grep";
pub const MULTIEDIT_TOOL_NAME: &str = "multiedit";
pub const QUESTION_TOOL_NAME: &str = "question";
pub const READ_TOOL_NAME: &str = "read";
pub const TASK_TOOL_NAME: &str = "task";
pub const TODOWRITE_TOOL_NAME: &str = "todo_write";
pub const VIEW_IMAGE_TOOL_NAME: &str = "view_image";
pub const WRITE_TOOL_NAME: &str = "write";

pub(crate) const PLAN_WRITE_RESTRICTED: &str = "write restricted to plan file in plan mode";
/// Whole seconds as `1h1m1s`. Hours are the largest unit, so a day reads `24h`.
pub fn compact_duration(secs: u64) -> String {
    COMPACT_DURATION.unsigned_duration_to_string(&Duration::from_secs(secs))
}

pub fn timeout_annotation(secs: u64) -> String {
    format!("{}{TIMEOUT_SUFFIX}", compact_duration(secs))
}

/// Whether {note} is what [`timeout_annotation`] writes.
pub fn is_timeout_annotation(note: &str) -> bool {
    note.strip_suffix(TIMEOUT_SUFFIX).is_some_and(|span| {
        !span.is_empty()
            && span
                .chars()
                .all(|c| c.is_ascii_digit() || COMPACT_DURATION_UNITS.contains(&c))
    })
}

pub type LocalToolResult = BoxFuture<'static, Result<String, String>>;
pub type LocalToolFn = Arc<dyn Fn(Value, ToolContext) -> LocalToolResult + Send + Sync>;
pub type LocalTools = Arc<HashMap<String, LocalTool>>;

/// A tool the session's host supplies: an ACP client tool, a subagent's
/// `structured_output`. Dispatch puts it ahead of the registry, so it carries
/// its own audience: a host tool must not reach a sandbox by wearing the name
/// of a registry tool that may.
#[derive(Clone)]
pub struct LocalTool {
    pub handler: LocalToolFn,
    pub audience: ToolAudience,
}

/// Coerces a closure into a [`LocalTool`]; the bound gives the boxed
/// future a coercion target that `Arc::new` alone does not.
pub fn local_tool<F>(audience: ToolAudience, f: F) -> LocalTool
where
    F: Fn(Value, ToolContext) -> LocalToolResult + Send + Sync + 'static,
{
    LocalTool {
        handler: Arc::new(f),
        audience,
    }
}

#[derive(Clone)]
pub struct ToolContext {
    pub provider: Arc<dyn Provider>,
    pub model: Arc<Model>,
    pub event_tx: EventSender,
    pub mode: AgentMode,
    /// The session this run belongs to. A subagent inherits its parent's,
    /// so a tool can always tell which conversation it is serving. `None`
    /// when there is no session at all, like the `maki index` one-shot.
    pub session_id: Option<SessionRef>,
    /// See [`crate::AgentParams::background_for`]. Every nested call clones
    /// this context, so batch and code_execution children carry it too.
    pub background_for: BackgroundFor,
    /// `None` in the agent that owns the session ([`MAIN_TASK_ID`]), the
    /// spawning call's `tool_use_id` in a subagent. A subagent shares
    /// `session_id` with its parent on purpose (provider affinity, hooks,
    /// otel), so this is what tells their chats apart.
    pub task_id: Option<Arc<str>>,
    pub tool_use_id: Option<String>,
    /// Tokens the calling agent's context holds at the moment the dispatch
    /// built this context, taken from that run's own gauge. `0` where no run
    /// backs the context: the interpreter, CLI one-shots, a background seed.
    pub context_size: u32,
    pub user_response_rx: Option<Arc<Mutex<UnboundedReceiver<String>>>>,
    /// See [`crate::Agent::with_reauth`]. Carried here so a subagent session
    /// offers a re-login only where its parent does.
    pub reauth: bool,
    /// Session-wide: a file the model has already seen is never injected again.
    pub loaded_instructions: LoadedInstructions,
    /// The file list resolved at session start, so a subdirectory walk never
    /// re-resolves it.
    pub instruction_files: Arc<Vec<String>>,
    /// Per model call, shared with its nested calls.
    pub call_instructions: CallInstructions,
    /// The model call this context serves, shared by its nested calls. `None`
    /// outside a model call (one-shots, plugin-opened sessions).
    pub call: Option<Arc<CallScope>>,
    /// Where a call moved off this run reports its result: the run's own
    /// mailbox. `None` outside an agent run (one-shots, the interpreter), so
    /// nothing there moves.
    pub mailbox: Option<SessionMailbox>,
    pub cancel: CancelToken,
    pub mcp: Option<McpSession>,
    pub deadline: Deadline,
    pub config: AgentConfig,
    pub tool_filter: Arc<ToolFilter>,
    pub tool_output_lines: ToolOutputLines,
    pub output_mode: ToolOutputMode,
    pub permissions: Arc<PermissionManager>,
    pub timeouts: maki_providers::Timeouts,
    pub file_access: Arc<FileAccess>,
    pub prompt_slots: Arc<ResolvedPrompts>,
    pub opts: RequestOptions,
    pub subagent_cancels: Arc<CancelMap<String>>,
    /// Shared with the run that spawned this tool, so a subagent's spend lands
    /// in the parent turn's totals.
    pub ledger: Arc<RunLedger>,
    pub registry: Arc<ToolRegistry>,
    pub workflow: bool,
    pub audience: ToolAudience,
    pub local_tools: LocalTools,
    /// Streams a dispatched child's live bufs and annotations back to its
    /// caller (`maki.agent.call_tool`). Never inherited: `to_tool_context`
    /// clears it, and each caller sets it for its own call only.
    pub live_sink: Option<UnboundedSender<ToolLive>>,
    pub model_policy: Arc<ModelPolicy>,
}

/// Live progress of a dispatched child tool, streamed while it runs.
pub enum ToolLive {
    Buf(Arc<SharedBuf>),
    Annotation(String),
    Usage(String),
    /// The plugin that answered the child's permission prompt.
    AllowedBy(Arc<str>),
    /// The child registered (`true`) or lost (`false`) a background hook.
    Movable(bool),
    /// The child runs as this subagent task, which `/tasks` lists on its own.
    Task(String),
}

/// The chat whose plan mode blocks this work's writes, see
/// [`crate::AgentSeed::background_write_block`].
#[derive(Clone, Default)]
pub enum BackgroundFor {
    /// Watched by the user: never blocked.
    #[default]
    None,
    Chat(MakiId),
    /// Foreground until the call moves, then the chat it moved to.
    Call(Arc<CallScope>),
}

impl BackgroundFor {
    pub fn chat(&self) -> Option<MakiId> {
        match self {
            Self::None => None,
            Self::Chat(chat) => Some(*chat),
            Self::Call(scope) => scope.home().map(|home| home.chat),
        }
    }
}

pub(crate) fn resolve_path(path: &str) -> Result<String, String> {
    let expanded = if let Some(rest) = path.strip_prefix("~/") {
        let home = HOME.as_deref().ok_or("cannot expand ~: HOME not set")?;
        home.join(rest).to_string_lossy().into_owned()
    } else if path == "~" {
        let home = HOME.as_deref().ok_or("cannot expand ~: HOME not set")?;
        home.to_string_lossy().into_owned()
    } else {
        path.to_string()
    };

    if Path::new(&expanded).is_relative() {
        let cwd = env::current_dir().map_err(|e| format!("cwd error: {e}"))?;
        Ok(cwd.join(&expanded).to_string_lossy().into_owned())
    } else {
        Ok(expanded)
    }
}

pub fn resolve_search_path(path: Option<&str>) -> Result<String, String> {
    match path {
        Some(p) => resolve_path(p),
        None => env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| format!("cwd error: {e}")),
    }
}

static HOME: LazyLock<Option<PathBuf>> = LazyLock::new(maki_storage::paths::home);

pub(crate) fn relative_path(path: &str) -> String {
    let p = Path::new(path);
    if let Ok(cwd) = env::current_dir()
        && let Ok(rel) = p.strip_prefix(&cwd)
    {
        return format_rel("", ".", rel);
    }
    if let Some(home) = HOME.as_deref()
        && let Ok(rel) = p.strip_prefix(home)
    {
        return format_rel("~/", "~", rel);
    }
    path.to_string()
}

fn format_rel(prefix: &str, fallback: &str, rel: &Path) -> String {
    let s = rel.to_string_lossy();
    if s.is_empty() {
        fallback.into()
    } else {
        format!("{prefix}{s}")
    }
}

static GITIGNORE: AtomicBool = AtomicBool::new(true);

/// The `agent.gitignore` setting, stored process-wide because the file index
/// and the `maki.fs` searches are shared by every session.
pub fn set_gitignore(respect: bool) {
    GITIGNORE.store(respect, Ordering::Relaxed);
}

pub fn gitignore() -> bool {
    GITIGNORE.load(Ordering::Relaxed)
}

/// Only switches the git rules. `.ignore` files always apply.
pub(crate) fn git_rules(wb: &mut WalkBuilder, respect: bool) -> &mut WalkBuilder {
    wb.git_ignore(respect)
        .git_global(respect)
        .git_exclude(respect)
}

/// `.git` is always excluded and `.ignore` files always apply. A root that
/// cannot be read is an error here, because the walk itself would drop it and
/// come back empty.
pub fn walk_builder_opts(
    root: &str,
    patterns: &[&str],
    gitignore: bool,
) -> Result<WalkBuilder, String> {
    if let Err(error) = fs::read_dir(root)
        && error.kind() == ErrorKind::PermissionDenied
    {
        return Err(format!("cannot read {root}: {error}"));
    }
    let mut ob = ignore::overrides::OverrideBuilder::new(root);
    ob.add("!.git").expect("!.git is a valid glob");

    for p in patterns {
        ob.add(p)
            .map_err(|e| format!("invalid glob pattern: {e}"))?;
    }

    let overrides = ob
        .build()
        .map_err(|e| format!("invalid glob pattern: {e}"))?;

    let mut wb = WalkBuilder::new(root);
    git_rules(wb.hidden(false).overrides(overrides), gitignore);
    Ok(wb)
}

pub fn mtime(path: &Path) -> SystemTime {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

pub(crate) fn truncate_bytes(line: &str, max_bytes: usize) -> String {
    if line.len() > max_bytes {
        let boundary = line.floor_char_boundary(max_bytes);
        format!("{}...", &line[..boundary])
    } else {
        line.to_owned()
    }
}

pub fn truncate_output(text: String, max_lines: usize, max_bytes: usize) -> String {
    const TRUNCATED_MARKER: &str = "[truncated]";
    let mut lines = text.lines();
    let mut result = String::new();
    let mut truncated = false;

    for _ in 0..max_lines {
        let Some(line) = lines.next() else { break };
        if !result.is_empty() {
            result.push('\n');
        }
        result.push_str(line);
        if result.len() > max_bytes {
            let boundary = result.floor_char_boundary(max_bytes);
            result.truncate(boundary);
            truncated = true;
            break;
        }
    }

    if !truncated && lines.next().is_some() {
        truncated = true;
    }

    if truncated {
        result.push('\n');
        result.push_str(TRUNCATED_MARKER);
    }
    result
}

fn registers_a_tool(name: &str) -> bool {
    maki_config::DEFAULT_BUILTINS.contains(&name)
        && !maki_config::PROVIDER_BUILTINS.contains(&name)
        && !maki_config::NON_TOOL_BUILTINS.contains(&name)
}

pub fn is_builtin_tool(name: &str) -> bool {
    registers_a_tool(name) || maki_config::EDIT_SUB_TOOLS.contains(&name)
}

pub fn all_builtin_tool_names() -> Vec<&'static str> {
    maki_config::DEFAULT_BUILTINS
        .iter()
        .filter(|name| registers_a_tool(name))
        .chain(maki_config::EDIT_SUB_TOOLS.iter())
        .copied()
        .collect()
}

use maki_providers::{Message, ProviderEvent, StreamResponse};

struct NullProvider;

impl Provider for NullProvider {
    fn stream_message<'a>(
        &'a self,
        _: &'a Model,
        _: &'a [Message],
        _: &'a str,
        _: &'a Value,
        _: &'a UnboundedSender<ProviderEvent>,
        _: RequestOptions,
        _: Option<&'a SessionRef>,
    ) -> BoxFuture<'a, Result<StreamResponse, crate::AgentError>> {
        Box::pin(async { unimplemented!() })
    }

    fn list_models(
        &self,
    ) -> BoxFuture<'_, Result<Vec<maki_providers::ModelInfo>, crate::AgentError>> {
        Box::pin(async { unimplemented!() })
    }
}

pub fn interpreter_ctx(
    mode: &AgentMode,
    event_tx: &EventSender,
    cancel: CancelToken,
    permissions: Arc<PermissionManager>,
    file_access: Arc<FileAccess>,
    user_response_rx: Option<Arc<Mutex<UnboundedReceiver<String>>>>,
    registry: Arc<ToolRegistry>,
) -> ToolContext {
    static PROVIDER: LazyLock<Arc<dyn Provider>> = LazyLock::new(|| Arc::new(NullProvider));
    static MODEL: LazyLock<Arc<Model>> =
        LazyLock::new(|| Arc::new(Model::from_spec("anthropic/claude-sonnet-4-20250514").unwrap()));
    ToolContext {
        provider: Arc::clone(&PROVIDER),
        model: Arc::clone(&MODEL),
        event_tx: event_tx.clone(),
        mode: mode.clone(),
        session_id: None,
        background_for: BackgroundFor::None,
        task_id: None,
        tool_use_id: None,
        context_size: 0,
        user_response_rx,
        reauth: false,
        loaded_instructions: LoadedInstructions::new(),
        instruction_files: Arc::new(default_instruction_files()),
        call_instructions: CallInstructions::default(),
        call: None,
        mailbox: None,
        cancel,
        mcp: None,
        deadline: Deadline::default(),
        config: AgentConfig::default(),
        tool_filter: Arc::default(),
        tool_output_lines: ToolOutputLines::default(),
        output_mode: ToolOutputMode::Full,
        permissions,
        timeouts: maki_providers::Timeouts::default(),
        file_access,
        prompt_slots: Arc::new(ResolvedPrompts::default()),
        opts: RequestOptions::default(),
        subagent_cancels: Arc::new(CancelMap::new()),
        ledger: Arc::default(),
        registry,
        workflow: false,
        audience: ToolAudience::MAIN,
        local_tools: LocalTools::default(),
        live_sink: None,
        model_policy: Arc::new(ModelPolicy::default()),
    }
}

/// Minimal ToolContext for CLI one-shot tool execution (e.g. `maki index`).
/// Allows everything, sends events to a dummy channel, uses no model.
pub fn cli_tool_ctx() -> ToolContext {
    let (tx, _rx) = unbounded_channel::<Envelope>();
    let event_tx = crate::EventSender::new(tx, 0);
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    interpreter_ctx(
        &AgentMode::Build,
        &event_tx,
        CancelToken::none(),
        Arc::new(PermissionManager::new(
            maki_config::PermissionsConfig {
                default: maki_config::DefaultEffect::Allow,
                rules: vec![],
                ..Default::default()
            },
            cwd.clone(),
            ProjectConfig::discover(&cwd),
            Arc::default(),
        )),
        FileAccess::fresh(),
        None,
        Arc::clone(ToolRegistry::global_arc()),
    )
}

pub mod test_support {
    use std::borrow::Cow;
    #[cfg(test)]
    use std::io::Write;

    use arc_swap::ArcSwap;
    use maki_providers::Timeouts;
    use maki_storage::id::MakiId;
    use tokio::sync::mpsc::unbounded_channel;

    use crate::live_session::AgentSeed;
    use crate::{Envelope, EventSender, ModelSlot, ToolOutput};

    use super::*;

    pub const GUARDED_TOOL_NAME: &str = "guarded_mock";
    #[cfg(test)]
    pub(crate) const IGNORE_FIXTURE_REPO: &str = "repo";
    #[cfg(test)]
    pub(crate) const GITIGNORED_FILE: &str = "mise.local.toml";
    #[cfg(test)]
    pub(crate) const IGNORE_FIXTURE_CONTENT: &str = "needle";

    /// A repo whose parent `.ignore` hides `node_modules/` and `*.o`, like a
    /// `~/.ignore`, and whose `.gitignore` hides a local config file.
    #[cfg(test)]
    pub(crate) fn ignore_fixture() -> tempfile::TempDir {
        let tmp = tempfile::TempDir::new().unwrap();
        fs::write(tmp.path().join(".ignore"), "node_modules/\n*.o\n").unwrap();
        let repo = tmp.path().join(IGNORE_FIXTURE_REPO);
        fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&repo)
            .status()
            .unwrap();
        fs::write(repo.join(".gitignore"), format!("{GITIGNORED_FILE}\n")).unwrap();
        for file in [
            "main.c",
            "main.o",
            GITIGNORED_FILE,
            "node_modules/pkg/index.js",
        ] {
            fs::write(repo.join(file), IGNORE_FIXTURE_CONTENT).unwrap();
        }
        tmp
    }

    /// Registry and routing tests care about the name and audience only, never
    /// about what the tool returns.
    pub fn mock_tool(name: &str, audience: ToolAudience) -> Arc<dyn registry::Tool> {
        mock_tool_with_schema(
            name,
            audience,
            serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
        )
    }

    pub fn mock_tool_with_schema(
        name: &str,
        audience: ToolAudience,
        schema: Value,
    ) -> Arc<dyn registry::Tool> {
        Arc::new(MockTool {
            name: name.to_owned(),
            audience,
            schema,
        })
    }

    struct MockTool {
        name: String,
        audience: ToolAudience,
        schema: Value,
    }

    struct MockInvocation;

    impl registry::ToolInvocation for MockInvocation {
        fn start_header(&self) -> registry::HeaderFuture {
            registry::HeaderFuture::Ready(registry::HeaderResult::plain("mock".into()))
        }
        fn execute<'a>(self: Box<Self>, _ctx: &'a ToolContext) -> registry::ExecFuture<'a> {
            Box::pin(async { Ok(ToolOutput::Plain(String::new().into())).into() })
        }
    }

    impl registry::Tool for MockTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
            "mock tool".into()
        }
        fn schema(&self) -> Value {
            self.schema.clone()
        }
        fn audience(&self) -> ToolAudience {
            self.audience
        }
        fn parse(
            &self,
            _input: &Value,
        ) -> Result<Box<dyn registry::ToolInvocation>, registry::ParseError> {
            Ok(Box::new(MockInvocation))
        }
    }

    pub struct GuardedMock;

    struct GuardedInvocation;

    impl registry::ToolInvocation for GuardedInvocation {
        fn start_header(&self) -> registry::HeaderFuture {
            registry::HeaderFuture::Ready(registry::HeaderResult::plain("mock".into()))
        }
        fn permission_scopes(&self) -> registry::BoxFuture<'_, Option<registry::PermissionScopes>> {
            Box::pin(std::future::ready(Some(
                registry::PermissionScopes::single("guarded".into()),
            )))
        }
        fn execute<'a>(self: Box<Self>, _ctx: &'a ToolContext) -> registry::ExecFuture<'a> {
            Box::pin(async {
                registry::ToolExecResult::from(Ok::<_, String>(ToolOutput::Plain("ok".into())))
            })
        }
    }

    impl registry::Tool for GuardedMock {
        fn name(&self) -> &str {
            GUARDED_TOOL_NAME
        }
        fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
            "guarded mock".into()
        }
        fn schema(&self) -> Value {
            serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false})
        }
        fn parse(
            &self,
            _input: &Value,
        ) -> Result<Box<dyn registry::ToolInvocation>, registry::ParseError> {
            Ok(Box::new(GuardedInvocation))
        }
    }

    static TEST_PERMISSIONS: LazyLock<Arc<PermissionManager>> = LazyLock::new(|| {
        Arc::new(PermissionManager::new(
            maki_config::PermissionsConfig {
                default: maki_config::DefaultEffect::Allow,
                rules: vec![],
                ..Default::default()
            },
            std::path::PathBuf::from("/tmp"),
            ProjectConfig::discover(Path::new("/tmp")),
            Arc::default(),
        ))
    });

    pub fn stub_ctx_with(
        mode: &AgentMode,
        event_tx: Option<&EventSender>,
        tool_use_id: Option<&str>,
    ) -> ToolContext {
        let fallback_tx;
        let event_tx = match event_tx {
            Some(tx) => tx,
            None => {
                fallback_tx = EventSender::new(unbounded_channel::<Envelope>().0, 0);
                &fallback_tx
            }
        };
        let mut ctx = interpreter_ctx(
            mode,
            event_tx,
            CancelToken::none(),
            Arc::clone(&TEST_PERMISSIONS),
            FileAccess::fresh(),
            None,
            Arc::new(ToolRegistry::new()),
        );
        ctx.tool_use_id = tool_use_id.map(String::from);
        ctx.output_mode = ToolOutputMode::Compact;
        ctx
    }

    pub fn stub_ctx(mode: &AgentMode) -> ToolContext {
        stub_ctx_with(mode, None, None)
    }

    pub fn stub_seed(id: MakiId) -> AgentSeed {
        let ctx = stub_ctx(&AgentMode::Build);
        let slot = ModelSlot {
            model: (*ctx.model).clone(),
            provider: ctx.provider,
        };
        AgentSeed::new(
            SessionRef::from(id),
            Arc::new(ArcSwap::from_pointee(slot)),
            AgentConfig::default(),
            ToolOutputLines::default(),
            ctx.permissions,
            None,
            Timeouts::default(),
            Arc::default(),
        )
    }

    #[cfg(test)]
    pub(crate) fn stub_ctx_with_permissions(
        mode: &AgentMode,
        permissions: Arc<PermissionManager>,
    ) -> ToolContext {
        let (tx, _rx) = unbounded_channel::<Envelope>();
        let event_tx = EventSender::new(tx, 0);
        let mut ctx = interpreter_ctx(
            mode,
            &event_tx,
            CancelToken::none(),
            permissions,
            FileAccess::fresh(),
            None,
            Arc::new(ToolRegistry::new()),
        );
        ctx.tool_use_id = None;
        ctx.output_mode = ToolOutputMode::Compact;
        ctx
    }

    /// Plays someone else's edit. It pushes the mtime ahead as well, because
    /// two writes close together can share one mtime on filesystems with
    /// coarse timestamps.
    #[cfg(test)]
    pub(crate) fn foreign_edit(path: &Path) {
        fs::OpenOptions::new()
            .append(true)
            .open(path)
            .and_then(|mut file| file.write_all(b"foreign"))
            .unwrap();
        future_mtime(path);
    }

    /// Plays a rewrite that leaves the content as it was.
    #[cfg(test)]
    pub(crate) fn future_mtime(path: &Path) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() + Duration::from_secs(10))
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};

    use tempfile::TempDir;
    use test_case::test_case;

    use super::test_support::{
        GITIGNORED_FILE, IGNORE_FIXTURE_CONTENT, IGNORE_FIXTURE_REPO, ignore_fixture,
    };
    use super::*;

    const LINE_LIMIT: usize = 500;
    const TEST_MODEL_SPEC: &str = "anthropic/claude-opus-4-8";

    /// The array a host hands in is the whole answer, but only where names can
    /// be read out of it. Something unreadable must not quietly come out as
    /// "no tools at all".
    #[test_case(serde_json::json!([{ TOOL_NAME_FIELD: READ_TOOL_NAME }]), true,  false ; "published_names_bind_the_filter")]
    #[test_case(serde_json::json!([]),                                    false, false ; "empty_array_publishes_nothing")]
    #[test_case(serde_json::json!([{ "description": "nameless" }]),       true,  true  ; "unreadable_array_falls_back_to_config")]
    #[test_case(serde_json::json!({}),                                    true,  true  ; "non_array_falls_back_to_config")]
    fn assembled_reads_its_filter_off_the_published_array(
        definitions: Value,
        read_matches: bool,
        write_matches: bool,
    ) {
        let model = Model::from_spec(TEST_MODEL_SPEC).unwrap();
        let tools = RequestTools::assembled(definitions, &AgentConfig::default(), &model);
        assert_eq!(tools.filter().matches(READ_TOOL_NAME), read_matches);
        assert_eq!(tools.filter().matches(WRITE_TOOL_NAME), write_matches);
    }

    #[test_case(true  ; "vision_model_keeps_view_image")]
    #[test_case(false ; "text_only_model_loses_view_image")]
    fn from_config_gates_view_image_on_vision(vision: bool) {
        let mut model = Model::from_spec(TEST_MODEL_SPEC).unwrap();
        model.supports_vision_override = Some(vision);
        let filter = ToolFilter::from_config(&AgentConfig::default(), &model, &[]);
        assert_eq!(filter.matches(VIEW_IMAGE_TOOL_NAME), vision);
        assert!(
            filter.matches(READ_TOOL_NAME),
            "unrelated tools stay enabled"
        );
    }

    #[test_case(30,  "30s timeout"   ; "seconds_only")]
    #[test_case(120, "2m timeout"    ; "minutes_only")]
    #[test_case(90,  "1m30s timeout" ; "mixed")]
    fn timeout_annotation_cases(secs: u64, expected: &str) {
        assert_eq!(timeout_annotation(secs), expected);
        assert!(is_timeout_annotation(expected));
    }

    #[test_case("network timeout" ; "words")]
    #[test_case(" timeout"        ; "no_span")]
    #[test_case("24 lines"        ; "another_note")]
    fn is_timeout_annotation_rejects(note: &str) {
        assert!(!is_timeout_annotation(note));
    }

    #[test_case(0,     "0s"     ; "zero")]
    #[test_case(3661,  "1h1m1s" ; "all_units")]
    #[test_case(90000, "25h"    ; "days_stay_in_hours")]
    fn compact_duration_cases(secs: u64, expected: &str) {
        assert_eq!(compact_duration(secs), expected);
    }

    #[test_case("short",                            "short"                             ; "short_passthrough")]
    #[test_case(&"x".repeat(LINE_LIMIT),       &"x".repeat(LINE_LIMIT)        ; "exact_boundary")]
    #[test_case(&"x".repeat(LINE_LIMIT + 500), &format!("{}...", "x".repeat(LINE_LIMIT)) ; "long_truncated")]
    #[test_case(&format!("{}\u{1F600}", "a".repeat(LINE_LIMIT - 1)), &format!("{}...", "a".repeat(LINE_LIMIT - 1)) ; "multibyte_char_boundary")]
    #[test_case(&format!("{}\u{0430}tail", "a".repeat(LINE_LIMIT - 1)), &format!("{}...", "a".repeat(LINE_LIMIT - 1)) ; "two_byte_char_boundary")]
    fn truncate_bytes_cases(input: &str, expected: &str) {
        let result = truncate_bytes(input, LINE_LIMIT);
        assert_eq!(result, expected);
    }

    #[test]
    fn truncate_output_respects_line_and_byte_limits() {
        const MAX_LINES: usize = 2000;
        const MAX_BYTES: usize = 50 * 1024;

        let many_lines: String = (0..MAX_LINES + 500)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let result = truncate_output(many_lines, MAX_LINES, MAX_BYTES);
        assert!(result.ends_with("[truncated]"));

        let many_bytes = "x".repeat(MAX_BYTES + 1000);
        let result = truncate_output(many_bytes, MAX_LINES, MAX_BYTES);
        assert!(result.ends_with("[truncated]"));
    }

    #[test]
    fn grep_search_finds_filters_and_skips_binary() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("a.txt"), "hello world\ngoodbye world").unwrap();
        fs::write(dir.path().join("b.rs"), "hello rust").unwrap();
        fs::write(dir.path().join("bin.dat"), b"hello \x00 binary").unwrap();
        let dir_str = dir.path().to_string_lossy().to_string();

        let mut params = grep::GrepParams::new("hello".into());
        params.path = Some(dir_str.clone());
        let entries = grep::grep_search(params).unwrap().entries;
        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"a.txt"));
        assert!(paths.contains(&"b.rs"));
        assert!(!paths.contains(&"bin.dat"));

        let mut params = grep::GrepParams::new("hello".into());
        params.path = Some(dir_str.clone());
        params.include = Some("*.rs".into());
        let entries = grep::grep_search(params).unwrap().entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "b.rs");

        let mut params = grep::GrepParams::new("zzzznotfound".into());
        params.path = Some(dir_str);
        let entries = grep::grep_search(params).unwrap().entries;
        assert!(entries.is_empty());
    }

    #[test]
    fn grep_search_single_file_preserves_filename() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("demo.rs");
        fs::write(&file, "fn main() {}\n").unwrap();

        let mut params = grep::GrepParams::new("fn main".into());
        params.path = Some(file.to_string_lossy().into());
        let entries = grep::grep_search(params).unwrap().entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "demo.rs");
    }

    #[test]
    fn grep_search_invalid_regex_returns_error() {
        let dir = TempDir::new().unwrap();
        let mut params = grep::GrepParams::new("[invalid".into());
        params.path = Some(dir.path().to_string_lossy().into());
        let err = grep::grep_search(params).unwrap_err();
        assert!(err.contains(grep::INVALID_REGEX), "got: {err}");
    }

    #[test]
    fn grep_search_multiline_groups_spanning_lines() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("span.rs"), "fn foo() {\n    bar\n}\n").unwrap();

        let mut params = grep::GrepParams::new("(?s)foo.*\\n}".into());
        params.path = Some(dir.path().to_string_lossy().into());
        let entries = grep::grep_search(params).unwrap().entries;
        assert_eq!(entries.len(), 1);
        let lines = &entries[0].groups[0].lines;
        assert!(lines.iter().any(|l| l.text.contains("foo") && l.is_match));
    }

    #[test]
    fn grep_search_context_lines_surround_matches() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("ctx.rs"),
            "l1\nl2\nA\nl4\nl5\nl6\nl7\nl8\nB\nl10\n",
        )
        .unwrap();

        let mut params = grep::GrepParams::new("A|B".into());
        params.path = Some(dir.path().to_string_lossy().into());
        params.context_before = 1;
        params.context_after = 1;
        let entries = grep::grep_search(params).unwrap().entries;
        assert_eq!(entries[0].groups.len(), 2);

        let g0 = &entries[0].groups[0].lines;
        assert!(g0.iter().any(|l| l.text == "l2" && !l.is_match));
        assert!(g0.iter().any(|l| l.text == "A" && l.is_match));

        let g1 = &entries[0].groups[1].lines;
        assert!(g1.iter().any(|l| l.text == "B" && l.is_match));
        assert!(g1.iter().any(|l| l.text == "l10" && !l.is_match));
    }

    #[test]
    fn grep_search_parallel_stable_under_repeated_calls() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let tied_mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        for i in 0..20u32 {
            let path = root.join(format!("f{i:03}.rs"));
            fs::write(&path, format!("needle {i}\n")).unwrap();
            let f = File::options().write(true).open(&path).unwrap();
            f.set_modified(tied_mtime).unwrap();
        }
        let path_str = root.to_string_lossy().to_string();

        let mut reference: Option<Vec<(String, usize, bool)>> = None;
        for _ in 0..20 {
            let mut params = grep::GrepParams::new("needle".into());
            params.path = Some(path_str.clone());
            params.limit = 1000;
            let entries = grep::grep_search(params).unwrap().entries;

            let flat: Vec<(String, usize, bool)> = entries
                .iter()
                .flat_map(|e| {
                    e.groups.iter().flat_map(|g| {
                        g.lines
                            .iter()
                            .map(|l| (e.path.clone(), l.line_nr, l.is_match))
                    })
                })
                .collect();
            match &reference {
                None => reference = Some(flat),
                Some(prev) => assert_eq!(flat, *prev),
            }
        }
    }

    #[test_case(10, 1, 3, Some((7, 7)) ; "drops_whole_files")]
    #[test_case(1,  5, 3, Some((2, 1)) ; "cuts_inside_a_file")]
    #[test_case(2,  2, 4, None         ; "exact_fit_omits_nothing")]
    fn grep_search_limit_reports_what_it_cut(
        files: u32,
        hits_per_file: usize,
        limit: usize,
        expected: Option<(usize, usize)>,
    ) {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        for i in 0..files {
            fs::write(
                root.join(format!("m_{i}.rs")),
                "hit\n".repeat(hits_per_file),
            )
            .unwrap();
        }

        let mut params = grep::GrepParams::new("hit".into());
        params.path = Some(root.to_string_lossy().into());
        params.limit = limit;
        let results = grep::grep_search(params).unwrap();

        let total_groups: usize = results.entries.iter().map(|e| e.groups.len()).sum();
        assert_eq!(total_groups, limit);
        assert_eq!(
            results.omitted,
            expected.map(|(groups, files)| grep::Omitted { groups, files })
        );
    }

    #[test]
    fn walk_builder_excludes_dot_git_shows_dotfiles_and_filters_globs() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();

        fs::create_dir_all(root.join(".git/objects")).unwrap();
        fs::write(root.join(".git/config"), "stuff").unwrap();
        fs::write(root.join(".git/objects/abc123"), "blob").unwrap();
        fs::write(root.join(".env"), "SECRET=42").unwrap();
        fs::write(root.join("lib.rs"), "pub fn foo() {}").unwrap();
        fs::write(root.join("main.py"), "print('hi')").unwrap();

        let root_str = root.to_string_lossy();
        let collect = |patterns: &[&str]| -> Vec<String> {
            // A developer's global gitignore decides for itself whether a
            // dotfile like `.env` is ignored, and this test is about our
            // filters, not theirs.
            let mut wb = walk_builder_opts(&root_str, patterns, true).unwrap();
            wb.git_global(false);
            wb.build()
                .flatten()
                .filter(|e| e.file_type().is_some_and(|ft| ft.is_file()))
                .map(|e| {
                    e.path()
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect()
        };

        let all = collect(&[]);
        assert!(all.contains(&"lib.rs".into()));
        assert!(all.contains(&".env".into()), "dotfiles must be shown");
        assert!(
            !all.iter().any(|p| p.starts_with(".git")),
            ".git must be excluded"
        );

        let rs_only = collect(&["*.rs"]);
        assert!(rs_only.contains(&"lib.rs".into()));
        assert!(!rs_only.contains(&"main.py".into()), "glob must filter");
        assert!(!rs_only.iter().any(|p| p.starts_with(".git")));
    }

    #[test]
    fn relative_path_cases() {
        let cwd = env::current_dir().unwrap();
        let home = maki_storage::paths::home().unwrap();

        let cases: &[(&str, &str)] = &[
            (&format!("{}/src/main.rs", cwd.display()), "src/main.rs"),
            (&cwd.to_string_lossy(), "."),
            (
                &format!("{}/.config/something.toml", home.display()),
                "~/.config/something.toml",
            ),
            ("/etc/hosts", "/etc/hosts"),
        ];
        for (input, expected) in cases {
            assert_eq!(relative_path(input), *expected, "input: {input}");
        }

        let no_partial = format!("{}sibling/file.txt", home.display());
        assert_eq!(relative_path(&no_partial), no_partial);
    }

    #[test]
    fn resolve_path_cases() {
        let cwd = env::current_dir().unwrap();
        let home = maki_storage::paths::home().unwrap();

        assert_eq!(
            resolve_path("~/foo/bar").unwrap(),
            home.join("foo/bar").to_string_lossy()
        );
        assert_eq!(resolve_path("~").unwrap(), home.to_string_lossy());
        assert_eq!(
            resolve_path("src/main.rs").unwrap(),
            cwd.join("src/main.rs").to_string_lossy()
        );

        // `/etc/hosts` is absolute on Unix (passed through unchanged) but
        // root-relative on Windows (no drive prefix, so `is_relative()` is
        // true and it gets joined with cwd, producing e.g. `C:\etc\hosts`).
        #[cfg(windows)]
        {
            #[allow(clippy::join_absolute_paths)]
            let expected = cwd.join("/etc/hosts");
            assert_eq!(
                resolve_path("/etc/hosts").unwrap(),
                expected.to_string_lossy()
            );
        }
        #[cfg(not(windows))]
        assert_eq!(resolve_path("/etc/hosts").unwrap(), "/etc/hosts");
    }

    #[cfg(unix)]
    #[test]
    fn walk_builder_reports_an_unreadable_root() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads a directory whatever its mode.
        if fs::read_dir(tmp.path()).is_ok() {
            return;
        }
        let root = tmp.path().to_string_lossy();
        let err = walk_builder_opts(&root, &[], true).unwrap_err();
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();

        assert!(err.contains(root.as_ref()), "got: {err}");
    }

    #[test_case(true,  &["main.c"]                  ; "gitignore_true_hides_gitignored_files")]
    #[test_case(false, &["main.c", GITIGNORED_FILE] ; "gitignore_false_keeps_parent_ignore_rules")]
    fn grep_and_walk_gitignore(gitignore: bool, expected_hits: &[&str]) {
        let tmp = ignore_fixture();
        let repo = tmp.path().join(IGNORE_FIXTURE_REPO);

        let mut found: Vec<String> = walk_builder_opts(&repo.to_string_lossy(), &[], gitignore)
            .unwrap()
            .build()
            .flatten()
            .filter(|e| e.file_type().is_some_and(|ft| ft.is_file()))
            .map(|e| {
                e.path()
                    .strip_prefix(&repo)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        found.sort();
        let mut expected_files = [&[".gitignore"], expected_hits].concat();
        expected_files.sort();
        assert_eq!(found, expected_files);

        let params = grep::GrepParams {
            path: Some(repo.to_string_lossy().into_owned()),
            gitignore,
            ..grep::GrepParams::new(IGNORE_FIXTURE_CONTENT.into())
        };
        let mut hits: Vec<String> = grep::grep_count(&params)
            .unwrap()
            .into_iter()
            .map(|file| {
                file.path
                    .strip_prefix(&repo)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        hits.sort();
        assert_eq!(hits, expected_hits);
    }

    #[test_case(true  ; "gitignore_true")]
    #[test_case(false ; "gitignore_false")]
    fn ignored_dir_given_as_root_is_walked(gitignore: bool) {
        let tmp = ignore_fixture();
        let ignored_dir = tmp.path().join(IGNORE_FIXTURE_REPO).join("node_modules");

        let found: Vec<PathBuf> = walk_builder_opts(&ignored_dir.to_string_lossy(), &[], gitignore)
            .unwrap()
            .build()
            .flatten()
            .filter(|e| e.file_type().is_some_and(|ft| ft.is_file()))
            .map(|e| e.path().strip_prefix(&ignored_dir).unwrap().to_owned())
            .collect();

        assert_eq!(found, [Path::new("pkg/index.js")]);
    }

    #[test]
    fn walk_builder_invalid_pattern_returns_error() {
        let tmp = TempDir::new().unwrap();
        let root_str = tmp.path().to_string_lossy();
        let err = walk_builder_opts(&root_str, &["["], true).unwrap_err();
        assert!(
            err.contains("invalid glob pattern"),
            "expected 'invalid glob pattern', got: {err}"
        );
    }

    #[test]
    fn all_builtin_names_no_duplicates() {
        let names = all_builtin_tool_names();
        let mut seen = std::collections::HashSet::new();
        for name in &names {
            assert!(seen.insert(name), "duplicate builtin tool name: {name}");
        }
    }

    #[test]
    fn provider_and_non_tool_plugins_are_not_tools() {
        for &name in maki_config::PROVIDER_BUILTINS
            .iter()
            .chain(maki_config::NON_TOOL_BUILTINS)
        {
            assert!(maki_config::DEFAULT_BUILTINS.contains(&name), "{name}");
            assert!(!is_builtin_tool(name), "{name}");
            assert!(!all_builtin_tool_names().contains(&name), "{name}");
        }
    }
}
