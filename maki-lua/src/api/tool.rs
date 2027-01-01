use std::borrow::Cow;
use std::cell::RefCell;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use maki_agent::agent::tool_dispatch::routed_view;
use maki_agent::permissions::is_universal_scope;
use maki_agent::prompt::{PromptId, Slot, SlotKind, ValidNames};
use maki_agent::tools::Tool;
use maki_agent::tools::registry::{Header, RegisteredTool, ToolRegistry};
use maki_agent::tools::schema::{
    ParamSchema, normalize_properties, to_json_schema, try_from_json, validate,
};
use maki_agent::tools::{
    BoxFuture, DescriptionContext, ExecFuture, HeaderFuture, HeaderResult, MovedCall, Parallel,
    ParseError, PermissionScopes, ToolAudience, ToolContext, ToolExecResult, ToolFilter,
    ToolInvocation, ToolReach, is_tool_enabled, timeout_annotation,
};
use maki_agent::{
    BufferSnapshot, CallScope, ImageMediaType, ImageSource, SharedBuf, TextOutput, ToolOutput,
};
use maki_config::{Effect, PermissionRule, ToolKey, ToolOutputLines};
use maki_lua_macro::{lua_fn, lua_table};
use mlua::{
    Function, Lua, LuaSerdeExt, LuaString, MultiValue, RegistryKey, Result as LuaResult, Table,
    Value as LuaValue,
};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

use crate::api::image::LuaImage;
use crate::api::options::{PluginOpts, register_options__doc, register_options__register};
use crate::api::slot::permission_list;
use crate::api::ui::buf::{BufHandle, line_to_lua};
use crate::api::util::command::{
    CommandEntry, CommandHandlerMap, LuaCommandWriter, UiAction, publish_command_snapshot,
    ui_roundtrip,
};
use crate::api::util::convert::{TableExt, json_to_lua, lua_to_json};
use crate::api::util::ctx::{LuaCtx, RestoreCtx};
use crate::api::util::pair::{Pair, try_pair};
use crate::plugin_permissions::{
    MANIFEST_FILE, Permission, PluginPermissions, PluginReach, require,
};
use crate::runtime::{
    HintContent, Lineage, LiveCtx, PromptHintCallbacks, PromptHintRegistration, PromptTarget,
    Request,
};

const TOOL_NAME_MAX: usize = 64;
const TOOL_HANDLER_RETURN_ERR: &str =
    "tool handler must return string or {output=string, is_error?=bool}";
const TIMEOUT_PARSE_ERR: &str = "register_tool: 'timeout' must be a positive number, 0, or false";
const NARGS_ERR: &str = r#"register_command: 'nargs' must be 0, 1, "?", "*", or "+""#;
const PERMISSION_RULE_KEYS: &[&str] = &["tool", "scope", "effect"];
const MAX_HINT_CONTENT_SIZE: usize = 1024 * 1024;
const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(3);
const PLAIN_HEADER_STYLE: &str = "tool";
pub const PERMISSION_SHAPE_ERR: &str = "must give 'permission' as one permission name, e.g. permission = \"fs_read\", or {} when the tool reaches nothing past the conversation";
pub const INERT_WITH_SCOPES_ERR: &str = "declares permission = {}, so it has nothing to prompt for. Remove 'permission_scopes', or name the capability it prompts for";
pub const INERT_WITH_MUTABLE_PATH_ERR: &str = "writes the file named in 'mutable_path', so it reaches 'fs_write'. Declare permission = \"fs_write\" instead of {}";

type DescribeFn = Box<dyn Fn(&str, &str, &Value) -> Option<String>>;

thread_local! {
    /// Lives on the Lua runtime thread only. Calling `Request::Describe` from
    /// that same thread would self-deadlock, so we resolve in-thread instead.
    static LOCAL_DESCRIBE: RefCell<Option<DescribeFn>> = const { RefCell::new(None) };
}

pub(crate) fn set_local_describe(f: impl Fn(&str, &str, &Value) -> Option<String> + 'static) {
    LOCAL_DESCRIBE.with(|c| *c.borrow_mut() = Some(Box::new(f)));
}

fn local_describe(plugin: &str, tool: &str, dctx: &Value) -> Option<Option<String>> {
    LOCAL_DESCRIBE.with(|c| c.borrow().as_ref().map(|f| f(plugin, tool, dctx)))
}

type ToolHandles = (Option<Function>, Option<Function>);
type ToolHandlesFn = Box<dyn Fn(&str) -> Option<ToolHandles>>;

thread_local! {
    static LOCAL_TOOL_HANDLES: RefCell<Option<ToolHandlesFn>> = const { RefCell::new(None) };
}

pub(crate) fn set_local_tool_handles(f: impl Fn(&str) -> Option<ToolHandles> + 'static) {
    LOCAL_TOOL_HANDLES.with(|c| *c.borrow_mut() = Some(Box::new(f)));
}

fn local_tool_handles(tool: &str) -> Option<ToolHandles> {
    LOCAL_TOOL_HANDLES.with(|c| c.borrow().as_ref().and_then(|f| f(tool)))
}

fn dctx_json(ctx: &DescriptionContext) -> Value {
    let mut obj = json!({
        "audience": ctx.audience.name().unwrap_or("main"),
        "workflow": ctx.workflow,
        "mcp": ctx.mcp,
    });
    match ctx.filter {
        ToolFilter::All => {}
        ToolFilter::Only(names) => obj["only"] = json!(names),
        ToolFilter::AllExcept(names) => obj["except"] = json!(names),
    }
    obj
}

#[derive(Clone)]
pub(crate) enum StartAnnotation {
    Count(Arc<str>),
    Timeout(Arc<str>),
}

#[derive(Clone)]
pub(crate) enum PermissionScopeKind {
    Field(Arc<str>),
    Callback,
}

pub(crate) enum PermissionScopeSpec {
    Field(Arc<str>),
    Callback(RegistryKey),
}

impl PermissionScopeSpec {
    fn kind(&self) -> PermissionScopeKind {
        match self {
            Self::Field(f) => PermissionScopeKind::Field(Arc::clone(f)),
            Self::Callback(_) => PermissionScopeKind::Callback,
        }
    }

    pub(crate) fn callback_key(self) -> Option<RegistryKey> {
        match self {
            Self::Callback(key) => Some(key),
            Self::Field(_) => None,
        }
    }
}

/// What a tool exposes to the model. Scopes never come alone, since without a
/// capability there is nothing to delegate. A capability alone is the
/// read-only shape: hooks and sessions still price it, no call ever prompts.
pub(crate) struct ToolPermission<S> {
    pub(crate) permission: Permission,
    pub(crate) scopes: Option<S>,
}

/// `permission = {}` or one capability. Kept as one enum so `{}` can never
/// carry scopes.
pub(crate) enum DeclaredReach<S> {
    Inert,
    Capability(ToolPermission<S>),
}

impl<S> DeclaredReach<S> {
    fn scopes(&self) -> Option<&S> {
        match self {
            Self::Inert => None,
            Self::Capability(p) => p.scopes.as_ref(),
        }
    }

    pub(crate) fn into_scopes(self) -> Option<S> {
        match self {
            Self::Inert => None,
            Self::Capability(p) => p.scopes,
        }
    }
}

impl DeclaredReach<PermissionScopeSpec> {
    pub(crate) fn kind(&self) -> DeclaredReach<PermissionScopeKind> {
        match self {
            Self::Inert => DeclaredReach::Inert,
            Self::Capability(p) => DeclaredReach::Capability(ToolPermission {
                permission: p.permission,
                scopes: p.scopes.as_ref().map(PermissionScopeSpec::kind),
            }),
        }
    }
}

const NEEDS_BACKGROUND_KEY: &str = "needs_background";
const PARALLEL_KEY: &str = "parallel";
const PARALLEL_SAME_TOOL: &str = "same_tool";
const PARALLEL_TYPE_ERR: &str = "register_tool: 'parallel' must be a boolean or \"same_tool\"";

/// What a tool offers only to a session whose model can move a call to the
/// background itself.
#[derive(Clone, Default)]
pub(crate) struct BackgroundOnly {
    pub(crate) tool: bool,
    pub(crate) params: Vec<String>,
}

impl BackgroundOnly {
    fn from_spec(spec: &Table, schema: &Value) -> LuaResult<Self> {
        let params: Vec<String> = schema
            .get("properties")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(_, param)| param.get(NEEDS_BACKGROUND_KEY) == Some(&Value::Bool(true)))
            .map(|(name, _)| name.clone())
            .collect();
        Ok(Self {
            tool: spec_opt(spec, NEEDS_BACKGROUND_KEY, "a boolean")?.unwrap_or(false),
            params,
        })
    }
}

/// What `register_tool` declared, carried unchanged from the pending entry
/// into the registered tool.
#[derive(Clone)]
pub(crate) struct ToolMeta {
    pub(crate) name: Arc<str>,
    pub(crate) description: String,
    pub(crate) schema: &'static ParamSchema,
    pub(crate) audience: ToolAudience,
    pub(crate) kind: Option<Arc<str>>,
    pub(crate) parallel: Parallel,
    pub(crate) mutable_path_field: Option<Arc<str>>,
    pub(crate) timeout: Option<Duration>,
    pub(crate) start_annotation: Option<StartAnnotation>,
    pub(crate) examples: Option<Value>,
    pub(crate) background_only: BackgroundOnly,
}

pub(crate) struct PendingTool {
    pub(crate) meta: ToolMeta,
    pub(crate) handler_key: RegistryKey,
    pub(crate) header_key: Option<RegistryKey>,
    pub(crate) restore_key: Option<RegistryKey>,
    pub(crate) start_key: Option<RegistryKey>,
    pub(crate) permission: Option<DeclaredReach<PermissionScopeSpec>>,
    pub(crate) describe_key: Option<RegistryKey>,
}

impl PendingTool {
    /// Every lua registry key the tool holds, so a rollback frees one list
    /// instead of one key per call site.
    pub(crate) fn registry_keys(self) -> impl Iterator<Item = RegistryKey> {
        [
            Some(self.handler_key),
            self.header_key,
            self.restore_key,
            self.start_key,
            self.describe_key,
            self.permission
                .and_then(|p| p.into_scopes()?.callback_key()),
        ]
        .into_iter()
        .flatten()
    }
}

pub(crate) type PendingTools = Arc<Mutex<Vec<PendingTool>>>;

/// A rule as declared, before it is checked against the tool it names. Native
/// and scoped by construction. [`resolve_rules`] turns it into the effective
/// [`PermissionRule`].
pub(crate) struct PendingRule {
    tool: Arc<str>,
    scope: String,
    effect: Effect,
    /// What the plugin held for the code that declared the rule, which a
    /// [`Ceiling`] may have cut below its grants.
    ///
    /// [`Ceiling`]: crate::plugin_permissions::Ceiling
    granted: PluginPermissions,
}

pub(crate) type PendingRules = Arc<Mutex<Vec<PendingRule>>>;

pub(crate) struct LuaTool {
    pub(crate) meta: ToolMeta,
    pub(crate) tx: UnboundedSender<Request>,
    pub(crate) plugin: Arc<str>,
    pub(crate) has_header_fn: bool,
    pub(crate) has_start_fn: bool,
    pub(crate) permission: Option<DeclaredReach<PermissionScopeKind>>,
    pub(crate) has_describe_fn: bool,
}

impl Tool for LuaTool {
    fn name(&self) -> &str {
        &self.meta.name
    }

    /// Only the Lua thread can answer in place. Every other caller gets the
    /// static text here and the plugin's own through [`Self::describe`].
    fn description(&self, ctx: &DescriptionContext) -> Cow<'_, str> {
        self.has_describe_fn
            .then(|| local_describe(&self.plugin, &self.meta.name, &dctx_json(ctx)))
            .flatten()
            .flatten()
            .map_or(Cow::Borrowed(&self.meta.description), Cow::Owned)
    }

    fn describe(&self, ctx: &DescriptionContext) -> Option<BoxFuture<'static, Option<String>>> {
        if !self.has_describe_fn {
            return None;
        }
        let (reply, answer) = oneshot::channel();
        let tool = Arc::clone(&self.meta.name);
        self.tx
            .send(Request::Describe {
                plugin: Arc::clone(&self.plugin),
                tool: Arc::clone(&tool),
                dctx: dctx_json(ctx),
                reply,
            })
            .ok()?;
        Some(Box::pin(async move {
            match timeout(DESCRIBE_TIMEOUT, answer).await {
                Ok(Ok(text)) => text,
                unanswered => {
                    tracing::warn!(
                        %tool,
                        ?unanswered,
                        "describe got no answer; falling back to static description"
                    );
                    None
                }
            }
        }))
    }

    fn schema(&self) -> Value {
        to_json_schema(self.meta.schema)
    }

    fn offered_schema(&self, background: bool) -> Option<Value> {
        if background {
            return Some(self.schema());
        }
        if self.meta.background_only.tool {
            return None;
        }
        let mut schema = self.schema();
        if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
            for param in &self.meta.background_only.params {
                properties.shift_remove(param);
            }
        }
        Some(schema)
    }

    fn audience(&self) -> ToolAudience {
        self.meta.audience
    }

    fn tool_kind(&self) -> Option<&str> {
        self.meta.kind.as_deref()
    }

    fn parallel(&self) -> Parallel {
        self.meta.parallel
    }

    fn examples(&self) -> Option<Value> {
        self.meta.examples.clone()
    }

    fn reach(&self) -> Option<ToolReach> {
        self.permission.as_ref().map(|declared| match declared {
            DeclaredReach::Inert => ToolReach::Inert,
            DeclaredReach::Capability(p) => ToolReach::Capability {
                permission: p.permission,
                prompted: p.scopes.is_some(),
            },
        })
    }

    fn parse(&self, input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        let validated = validate(self.meta.schema, input.clone())?;
        let permission_state = match self.permission.as_ref().and_then(DeclaredReach::scopes) {
            Some(PermissionScopeKind::Field(field)) => {
                let scope = validated.get(field.as_ref()).and_then(|v| v.as_str());
                PermissionState::Ready(Some(match scope {
                    Some(s) => PermissionScopes::single(s.to_owned()),
                    None => PermissionScopes::force_prompt(validated.to_string()),
                }))
            }
            Some(PermissionScopeKind::Callback) => PermissionState::NeedsCompute,
            None => PermissionState::Ready(None),
        };
        Ok(Box::new(LuaToolInvocation {
            tool: Arc::clone(&self.meta.name),
            plugin: Arc::clone(&self.plugin),
            has_header_fn: self.has_header_fn,
            has_start_fn: self.has_start_fn,
            input: validated,
            tx: self.tx.clone(),
            permission_state,
            mutable_path_field: self.meta.mutable_path_field.clone(),
            timeout: self.meta.timeout,
            start_annotation: self.meta.start_annotation.clone(),
        }))
    }
}

enum PermissionState {
    Ready(Option<PermissionScopes>),
    NeedsCompute,
}

struct LuaToolInvocation {
    tool: Arc<str>,
    plugin: Arc<str>,
    has_header_fn: bool,
    has_start_fn: bool,
    input: Value,
    tx: UnboundedSender<Request>,
    permission_state: PermissionState,
    mutable_path_field: Option<Arc<str>>,
    timeout: Option<Duration>,
    start_annotation: Option<StartAnnotation>,
}

impl ToolInvocation for LuaToolInvocation {
    fn start_header(&self) -> HeaderFuture {
        if !self.has_header_fn {
            return HeaderFuture::Ready(HeaderResult::plain(self.tool.to_string()));
        }
        let (reply_tx, reply_rx) = oneshot::channel::<HeaderResult>();
        let tool = Arc::clone(&self.tool);
        let plugin = Arc::clone(&self.plugin);
        let input = self.input.clone();
        let tx = self.tx.clone();
        HeaderFuture::Pending {
            fallback: Arc::clone(&tool),
            fut: Box::pin(async move {
                let sent = tx.send(Request::ComputeHeader {
                    plugin,
                    tool: Arc::clone(&tool),
                    input,
                    reply: reply_tx,
                });
                if sent.is_err() {
                    return HeaderResult::plain(tool.to_string());
                }
                reply_rx
                    .await
                    .unwrap_or_else(|_| HeaderResult::plain(tool.to_string()))
            }),
        }
    }

    fn start_annotation(&self) -> Option<String> {
        match self.start_annotation.as_ref()? {
            StartAnnotation::Timeout(field) => {
                let secs = self.input.get(field.as_ref())?.as_u64()?;
                Some(timeout_annotation(secs))
            }
            StartAnnotation::Count(field) => {
                let field = field.as_ref();
                let n = self.input.get(field)?.as_array()?.len();
                let (singular, plural) = if let Some(stem) = field.strip_suffix('s') {
                    (stem, field)
                } else {
                    (field, &*format!("{field}s"))
                };
                let label = if n == 1 { singular } else { plural };
                Some(format!("{n} {label}"))
            }
        }
    }

    fn start<'a>(&'a self, ctx: &'a ToolContext) -> BoxFuture<'a, ()> {
        let id = ctx.tool_use_id.as_ref().filter(|_| self.has_start_fn);
        let Some(id) = id else {
            return Box::pin(std::future::ready(()));
        };
        let (reply_tx, reply_rx) = oneshot::channel::<()>();
        let req = Request::StartTool {
            plugin: Arc::clone(&self.plugin),
            tool: Arc::clone(&self.tool),
            input: self.input.clone(),
            live: LiveCtx {
                event_tx: ctx.event_tx.clone(),
                tool_use_id: id.clone(),
            },
            ctx: Box::new(LuaCtx::start(ctx)),
            reply: reply_tx,
            nested: crate::runtime::under_inflight_slot(),
        };
        let tx = self.tx.clone();
        Box::pin(async move {
            if tx.send(req).is_ok() {
                let _ = reply_rx.await;
            }
        })
    }

    fn permission_scopes(&self) -> BoxFuture<'_, Option<PermissionScopes>> {
        match &self.permission_state {
            PermissionState::Ready(v) => Box::pin(std::future::ready(v.clone())),
            PermissionState::NeedsCompute => {
                let (reply_tx, reply_rx) = oneshot::channel();
                let tx = self.tx.clone();
                let plugin = Arc::clone(&self.plugin);
                let tool = Arc::clone(&self.tool);
                let input = self.input.clone();
                let fallback = input.to_string();
                Box::pin(async move {
                    if tx
                        .send(Request::ComputePermissionScopes {
                            plugin,
                            tool,
                            input,
                            reply: reply_tx,
                        })
                        .is_err()
                    {
                        return Some(PermissionScopes::force_prompt(fallback));
                    }
                    match reply_rx.await {
                        Ok(Some(scopes)) => Some(scopes),
                        _ => Some(PermissionScopes::force_prompt(fallback)),
                    }
                })
            }
        }
    }

    fn mutable_path(&self) -> Option<&Path> {
        let field = self.mutable_path_field.as_deref()?;
        let val = self.input.get(field)?.as_str()?;
        Some(Path::new(val))
    }

    fn execute<'a>(self: Box<Self>, ctx: &'a ToolContext) -> ExecFuture<'a> {
        // Read here on the caller's stack, not inside the future: a call a Lua
        // tool dispatched is built while its parent is being polled, and that
        // is the only moment we can tell it runs under the parent's slot.
        let nested = crate::runtime::under_inflight_slot();
        let plugin = self.plugin;
        let tool = self.tool;
        let input = self.input;
        let tx = self.tx;
        let tool_timeout = self.timeout;

        Box::pin(async move {
            let deadline_at = ctx.deadline.at();
            let effective_secs = match tool_timeout
                .map(|timeout| timeout.as_secs())
                .or(deadline_at.map(|_| u64::MAX))
                .map(|secs| ctx.deadline.cap_timeout(secs))
                .transpose()
            {
                Ok(secs) => secs,
                Err(e) => return Err(e).into(),
            };

            let (reply_tx, reply_rx) = oneshot::channel::<ToolCallReply>();
            let live = ctx.tool_use_id.clone().map(|id| LiveCtx {
                event_tx: ctx.event_tx.clone(),
                tool_use_id: id,
            });
            let lua_ctx = LuaCtx::handler(ctx);

            if tx
                .send(Request::CallTool {
                    plugin: Arc::clone(&plugin),
                    tool: Arc::clone(&tool),
                    input,
                    ctx: Box::new(lua_ctx),
                    deadline: deadline_at,
                    reply: reply_tx,
                    live,
                    nested,
                })
                .is_err()
            {
                return Err("lua thread disconnected".to_string()).into();
            }

            let recv = async { Some(reply_rx.await) };
            let call = ctx.call.as_deref();
            let own_call = call.is_some_and(|call| ctx.tool_use_id.as_deref() == Some(call.id()));
            let result = match effective_secs {
                Some(secs) => tokio::select! {
                    reply = recv => reply,
                    () = backstop(Duration::from_secs(secs), call, own_call) => None,
                },
                None => recv.await,
            };

            match result {
                None => Err(format!(
                    "plugin {} tool {} exceeded timeout ({}s)",
                    plugin,
                    tool,
                    effective_secs.unwrap_or(0)
                ))
                .into(),
                Some(Err(_)) => Err("lua thread disconnected".to_string()).into(),
                Some(Ok(reply)) => reply.into_exec_result(),
            }
        })
    }
}

/// Ends the wait after {timeout}, unless {call} moved to the background
/// first. A moved call, and every call nested in it, runs until its work ends
/// or someone stops it.
///
/// A move and the timeout can land at the same moment. For the model call
/// itself ({own_call}) the timeout ends the call through the same trigger a
/// move claims, so only one wins: the receipt is the reply, or the move finds
/// the call already ended.
async fn backstop(timeout: Duration, call: Option<&CallScope>, own_call: bool) {
    let Some(call) = call else {
        sleep(timeout).await;
        return;
    };
    let lapsed = async {
        sleep(timeout).await;
        if own_call {
            call.end()
        } else {
            call.home().is_none()
        }
    };
    let moved = async {
        call.moved().await;
        false
    };
    let ended = tokio::select! {
        biased;
        ended = lapsed => ended,
        ended = moved => ended,
    };
    if !ended {
        std::future::pending::<()>().await;
    }
}

fn parse_slot(spec: &Table) -> LuaResult<Slot> {
    spec.get::<String>("slot")
        .map_err(|_| mlua::Error::runtime("'slot' is required"))?
        .parse()
        .map_err(|_| {
            mlua::Error::runtime(format!("unknown 'slot'. Valid: {}", Slot::valid_names()))
        })
}

fn parse_prompt_field(spec: &Table) -> LuaResult<Option<Vec<PromptId>>> {
    let parse_one = |s: &str| -> mlua::Result<PromptId> {
        s.parse().map_err(|_| {
            mlua::Error::runtime(format!(
                "unknown 'prompt'. Valid: {}",
                PromptId::valid_names()
            ))
        })
    };
    match spec.get::<LuaValue>("prompt") {
        Ok(LuaValue::String(s)) => Ok(Some(vec![parse_one(&s.to_str()?)?])),
        Ok(LuaValue::Table(t)) => {
            let mut ids = Vec::new();
            for pair in t.sequence_values::<LuaString>() {
                ids.push(parse_one(&pair?.to_str()?)?);
            }
            if ids.is_empty() {
                return Err(mlua::Error::runtime(
                    "'prompt' table is empty or has no sequence entries; expected a list like {\"system\", \"general\"}",
                ));
            }
            Ok(Some(ids))
        }
        Ok(LuaValue::Nil) | Err(_) => Ok(None),
        Ok(_) => Err(mlua::Error::runtime(
            "'prompt' must be a string or list of strings",
        )),
    }
}

fn parse_hint_content(lua: &Lua, spec: &Table, target: PromptTarget) -> LuaResult<HintContent> {
    if !spec.contains_key("content")? {
        return Err(mlua::Error::runtime("'content' is required"));
    }
    match spec.get::<LuaValue>("content")? {
        LuaValue::String(s) => {
            let text = s.to_string_lossy();
            if text.is_empty()
                && matches!(target, PromptTarget::Slot(slot) if slot.kind() == SlotKind::Aggregate)
            {
                return Err(mlua::Error::runtime("'content' must not be empty"));
            }
            if text.len() > MAX_HINT_CONTENT_SIZE {
                return Err(mlua::Error::runtime(format!(
                    "content exceeds the {} byte limit",
                    MAX_HINT_CONTENT_SIZE
                )));
            }
            Ok(HintContent::Static(text))
        }
        LuaValue::Function(f) if matches!(target, PromptTarget::Slot(_)) => {
            Ok(HintContent::Callback(lua.create_registry_value(f)?))
        }
        _ if matches!(target, PromptTarget::Slot(_)) => Err(mlua::Error::runtime(
            "'content' must be a string or function",
        )),
        _ => Err(mlua::Error::runtime("'content' must be a string")),
    }
}

fn register_prompt(
    lua: &Lua,
    plugin: Arc<str>,
    prompts: Option<Vec<PromptId>>,
    tools: Vec<String>,
    target: PromptTarget,
    content: HintContent,
) -> LuaResult<()> {
    let explicit = prompts.is_some();
    let replacing = match target {
        PromptTarget::Slot(slot) => slot.kind() == SlotKind::Singleton,
        PromptTarget::Section(_) | PromptTarget::Template => true,
    };
    let prompts = prompts.unwrap_or_else(|| {
        if replacing {
            vec![PromptId::System]
        } else {
            PromptId::ALL.to_vec()
        }
    });
    let mut map = lua
        .app_data_mut::<PromptHintCallbacks>()
        .ok_or_else(|| mlua::Error::runtime("not initialized"))?;
    let registrations = map.entry(plugin).or_default();
    let discarded = if replacing {
        registrations
            .extract_if(.., |registration| {
                if registration.target != target {
                    return false;
                }
                registration.prompts.retain(|pid| !prompts.contains(pid));
                registration.prompts.is_empty()
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    registrations.push(PromptHintRegistration {
        prompts,
        tools,
        explicit,
        target,
        content,
    });
    drop(map);
    for registration in discarded {
        if let HintContent::Callback(key) = registration.content {
            lua.remove_registry_value(key)?;
        }
    }
    Ok(())
}

/// Register a new tool the agent can call. This is the main way plugins add
/// capabilities to the agent. The tool is queued during plugin load and
/// committed to the registry once the plugin finishes loading.
///
/// Your {spec} table must include a name, a description (the model reads it
/// to decide when to use the tool), a JSON Schema for the input, and a handler
/// function. The handler receives `(input, ctx)` and returns either a plain
/// string or a table with richer output fields.
/// Invalid UTF-8 in the returned text becomes U+FFFD.
///
/// `ctx:output_mode()` returns "compact" when the result goes to the model and
/// "full" when code such as `code_execution` made the call. Apply output limits
/// only in compact mode.
///
/// `ctx:context_usage()` returns `{ size, window }` for the agent that made
/// the call: the tokens in its context and its context window, as they were
/// when the call started. A subagent gets its own numbers. Outside a handler,
/// as in `start` and restore, it returns `(nil, err)`.
///
/// @param spec table Tool specification:
///   name            (string)   Required. ASCII identifier, up to 64 chars ([a-zA-Z_][a-zA-Z0-9_]*).
///   description     (string)   Required. Non-empty description shown to the model.
///   schema          (table)    Required. JSON Schema object describing the tool's input parameters.
///                              `properties` can be a map (`{ path = { ... } }`) or a list
///                              (`{ { name = "path", ... } }`). The list form is recommended:
///                              Lua tables with string keys do not preserve insertion order,
///                              but the list form does, and constrained decoding engines
///                              can produce malformed tool calls when properties appear in
///                              unexpected orders. Both forms are converted to an ordered
///                              map at registration time.
///                              A property can also carry keys the model never sees:
///                                alias         (string|string[]) Other names the model may send for this property, with the real name winning when both arrive.
///                                hint          (string)  Appended to the error when this required property is missing or its enum value does not match.
///                                value_alias   (table)   Enum values the model may send in place of a variant, e.g. `{ done = "completed" }`. Each target must be a variant.
///                                accept_single (boolean) When this required array of objects is missing, accept its item's fields sent at the parent level and wrap them into a one-item array.
///   handler         (function) Required. Called with `(input, ctx)` when the tool is invoked.
///                              Must return a string or a table with any of these fields:
///                                llm_output  (string)  Result text for the model or the calling code.
///                                is_error    (boolean) When true, the result is treated as an error.
///                                body        (BufHandle) Rich rendered body shown in the UI.
///                                header      (BufHandle) One-line header shown before the body.
///                                format      (string)  "plain" (default) or "markdown".
///                                annotation  (string)  Short label shown next to the tool call.
///                                written_path (string) Path of a file written by the tool.
///                                diff_path   (string)  Path for a diff output block.
///                                diff_before (string)  Before text of the diff.
///                                diff_after  (string)  After text of the diff.
///                                image       (maki.image.Image|table) An Image, or { media_type: string, data: string } base64 image.
///                                state       (any)     Serializable state forwarded to restore.
///   audiences       (string[]) Which model audiences see the tool. Values: "main", "sub", "all". Default: all audiences.
///   kind            (string)   Optional grouping label (e.g. "filesystem").
///   parallel        (boolean|string) Which calls next to it in the model's turn a call may run beside. Default: false, which runs it alone and in the model's order, so the next call sees what it changed. `true` runs it beside other tools that set `true`. Use it for a tool that only reads, or whose calls are meant to run side by side. `"same_tool"` runs it beside calls to the same tool only.
///   timeout         (number)   Execution timeout in seconds. 0 or false disables. Default: inherits agent deadline.
///   header          (function) Optional. `header(input)` returns a string or Buf for the one-line header, or `{ header = string_or_buf, compact = text }`. The optional `compact` string supplies alternate plain text for live subagent cards. Only its first line is used, trimmed. A blank line falls back to the regular header.
///   restore         (function) Optional. Called to re-render a previous tool result. Receives `(tool_name, input, output, ctx)`.
///   start           (function) Optional. Called when the tool call starts, before the handler runs.
///   describe        (function) Optional. Returns a custom description string for the current context.
///   examples        (table)    Optional. Array of example input objects for documentation.
///   permission_scopes (string|function) Field name in schema (string) or `function(input)` returning a list of path scopes that need write permission. Declaring it is what puts the tool in front of the permission prompt, and it requires `permission`.
///   permission      (string|table) The capability the tool reaches: "fs_read", "fs_write", "net", "run", or "env". Your plugin must hold it, and so must any plugin that pre-approves the tool, hooks it, or hands it to a session. Without `permission_scopes` the tool never prompts, the right declaration for read-only tools. Pass `{}` when the handler calls no guarded `maki` function and no other tool. Such a tool needs no grant and is free to hand to a session. It cannot have `permission_scopes` or `mutable_path`, and older maki versions refuse it, so set `min_maki_version`. Leaving `permission` out costs those plugins every permission except `agent` and `input`.
///   mutable_path    (string)   Schema field name (type: string) for the primary path the tool writes. Required with `permission = "fs_write"`. Declaring it is what gets the tool, from the dispatcher and never from the handler: serialization of concurrent calls on that file, the stale-read rejection, the plan-mode block, and the permission boundary check.
///   start_annotation (string|table) Schema field used to annotate the start header with a count (string) or timeout (`{ field, kind="timeout" }`).
///   needs_background (boolean) Offer the tool only to a model that can move a call to the background itself: the main agent of a session where background tasks are on. Default: false. A schema property can set the same key to hide just that (optional) parameter. The choice is made when the session's tool list is built, and a call that names a hidden parameter still validates.
/// @return
/// @example
/// maki.api.register_tool({
///   name = "word_count",
///   description = "Count words in a file.",
///   kind = "read",
///   schema = {
///     type = "object",
///     properties = { path = { type = "string", description = "File path" } },
///     required = { "path" },
///   },
///   handler = function(input)
///     local f = io.open(input.path, "r")
///     if not f then return { llm_output = "file not found", is_error = true } end
///     local n = 0
///     for _ in f:read("*a"):gmatch("%S+") do n = n + 1 end
///     f:close()
///     return tostring(n) .. " words"
///   end,
/// })
#[lua_fn]
fn register_tool(
    lua: &Lua,
    #[ctx] pending: PendingTools,
    #[ctx] reach: PluginReach,
    spec: Table,
) -> LuaResult<()> {
    let name: String = spec
        .get("name")
        .map_err(|_| mlua::Error::runtime("register_tool: missing 'name'"))?;
    if !is_valid_tool_name(&name) {
        return Err(mlua::Error::runtime(format!(
            "register_tool: invalid name '{name}'"
        )));
    }
    let description: String = spec.get("description").unwrap_or_default();
    if description.trim().is_empty() {
        return Err(mlua::Error::runtime(
            "register_tool: description must be non-empty",
        ));
    }
    let handler: Function = spec
        .get("handler")
        .map_err(|_| mlua::Error::runtime("register_tool: missing 'handler'"))?;
    let schema_table: LuaValue = spec
        .get("schema")
        .map_err(|_| mlua::Error::runtime("register_tool: missing 'schema'"))?;
    let audiences: Option<mlua::Table> = spec.opt("audiences").ok().flatten();

    let schema_val: Value = lua.from_value(schema_table)?;
    let schema_val = normalize_properties(schema_val).map_err(mlua::Error::runtime)?;
    let param_schema = try_from_json(&schema_val).map_err(mlua::Error::runtime)?;

    if !spec.get::<LuaValue>("permission_scope")?.is_nil() {
        return Err(mlua::Error::runtime(
            "register_tool: 'permission_scope' was removed; use permission_scopes = \"<field>\" or permission_scopes = function(input) ... end",
        ));
    }
    let mutable_path_field = require_schema_field(&spec, "mutable_path", &schema_val)?;
    let permission = parse_tool_permission(lua, &spec, &name, &schema_val, reach.permissions())?;
    if mutable_path_field.is_some() && matches!(permission, Some(DeclaredReach::Inert)) {
        return Err(mlua::Error::runtime(format!(
            "register_tool: '{name}' {INERT_WITH_MUTABLE_PATH_ERR}"
        )));
    }
    if mutable_path_field.is_none()
        && matches!(&permission, Some(DeclaredReach::Capability(p)) if p.permission == Permission::FsWrite)
    {
        return Err(mlua::Error::runtime(format!(
            "register_tool: '{name}' declares permission 'fs_write' but no 'mutable_path', \
             so write serialization, the stale-read check, the plan-mode block and the \
             boundary check would all be silently skipped. Add 'mutable_path' naming the \
             schema field that holds the path it writes"
        )));
    }

    let header_fn: Option<Function> = spec.opt("header").ok().flatten();
    let restore_fn: Option<Function> = spec.opt("restore").ok().flatten();
    let start_fn: Option<Function> = spec.opt("start").ok().flatten();
    let kind: Option<Arc<str>> = spec
        .get::<String>("kind")
        .ok()
        .map(|s| Arc::from(s.as_str()));
    let parallel = parse_parallel(&spec)?;
    let audience = parse_audience(audiences, ToolAudience::default())?;
    let background_only = BackgroundOnly::from_spec(&spec, &schema_val)?;
    let timeout = parse_timeout(&spec)?;
    let start_annotation = parse_start_annotation(&spec, &schema_val)?;
    let handler_key: RegistryKey = lua.create_registry_value(handler)?;
    let header_key = header_fn
        .map(|f| lua.create_registry_value(f))
        .transpose()?;
    let restore_key = restore_fn
        .map(|f| lua.create_registry_value(f))
        .transpose()?;
    let start_key = start_fn.map(|f| lua.create_registry_value(f)).transpose()?;

    let describe_fn: Option<Function> = spec.opt("describe").ok().flatten();
    let describe_key = describe_fn
        .map(|f| lua.create_registry_value(f))
        .transpose()?;

    let examples: Option<Value> =
        spec_opt::<Table>(&spec, "examples", "a table (array of example inputs)")?
            .map(|t| lua.from_value(LuaValue::Table(t)))
            .transpose()
            .map_err(|e| mlua::Error::runtime(format!("register_tool: invalid examples: {e}")))?;

    let name: Arc<str> = Arc::from(name.as_str());

    pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(PendingTool {
            meta: ToolMeta {
                name,
                description,
                schema: param_schema,
                audience,
                kind,
                parallel,
                mutable_path_field,
                timeout,
                start_annotation,
                examples,
                background_only,
            },
            handler_key,
            header_key,
            restore_key,
            start_key,
            permission,
            describe_key,
        });

    Ok(())
}

/// Declare an agent permission rule for a native tool. Use it to pre-allow
/// (or pre-deny) tool calls on paths your plugin owns, like a storage
/// directory outside the working dir, so the user is not prompted for them.
///
/// Rules live as long as the plugin is loaded: a reload replaces them, and a
/// reload that registers none clears the old ones. User config and session
/// deny rules always win over a plugin allow.
///
/// An allow is delegation, not escalation: it needs the `permission` the
/// target tool declares, so a plugin can only pre-approve what it could
/// already do itself. A deny needs no permission. An allow on a tool that
/// never prompts (`permission` without `permission_scopes`) has nothing to
/// pre-approve and is dropped.
///
/// Allows are checked once the plugin finishes loading, so a plugin may
/// pre-approve a tool it registers itself. One that does not hold up (no such
/// tool, a tool with no `permission_scopes` that is never checked, or a
/// permission the plugin lacks) is dropped with a warning in the log while the
/// rest of the plugin loads. Without the rule the call simply prompts.
///
/// @param spec table Rule specification:
///   tool   (string) Required. Native tool name (e.g. "edit", "write").
///                   MCP tools and the "*" wildcard are not allowed.
///   scope  (string) Required. Scope pattern the rule applies to, e.g.
///                   "/abs/dir/**" for a directory subtree. An allow whose
///                   pattern matches every scope ("*", "**", "/*", "/**") is
///                   refused: name the paths or commands it covers. A deny may
///                   cover everything.
///   effect (string) Optional. "allow" (default) or "deny".
/// @return
/// @example
/// maki.api.register_permission_rule({
///   tool = "write",
///   scope = notes_dir .. "/**",
/// })
#[lua_fn]
fn register_permission_rule(
    lua: &Lua,
    #[ctx] pending_rules: PendingRules,
    #[ctx] reach: PluginReach,
    spec: Table,
) -> LuaResult<()> {
    for entry in spec.pairs::<String, LuaValue>() {
        let (key, _) = entry.map_err(|_| {
            mlua::Error::runtime("register_permission_rule: spec keys must be strings")
        })?;
        if !PERMISSION_RULE_KEYS.contains(&key.as_str()) {
            return Err(mlua::Error::runtime(format!(
                "register_permission_rule: unknown key '{key}' (valid: tool, scope, effect)"
            )));
        }
    }

    let tool: String = spec.get("tool").map_err(|_| {
        mlua::Error::runtime("register_permission_rule: 'tool' must be a native tool name string")
    })?;
    let tool = match ToolKey::parse(&tool) {
        Ok(ToolKey::Native(name)) => name,
        Ok(_) => {
            return Err(mlua::Error::runtime(
                "register_permission_rule: only native tools are allowed (no wildcard or MCP)",
            ));
        }
        Err(e) => {
            return Err(mlua::Error::runtime(format!(
                "register_permission_rule: {e}"
            )));
        }
    };

    let scope: String = spec
        .get("scope")
        .map_err(|_| mlua::Error::runtime("register_permission_rule: 'scope' must be a string"))?;
    if scope.is_empty() {
        return Err(mlua::Error::runtime(
            "register_permission_rule: 'scope' must be non-empty",
        ));
    }
    let effect = spec
        .opt::<String>("effect")
        .map_err(|_| mlua::Error::runtime("register_permission_rule: 'effect' must be a string"))?;
    let effect = match effect.as_deref() {
        None | Some("allow") => Effect::Allow,
        Some("deny") => Effect::Deny,
        Some(other) => {
            return Err(mlua::Error::runtime(format!(
                "register_permission_rule: invalid effect '{other}' (expected \"allow\" or \"deny\")"
            )));
        }
    };
    // A deny that covers everything is the safest rule a plugin can write, so
    // only an allow is refused.
    if effect == Effect::Allow && is_universal_scope(&scope) {
        return Err(mlua::Error::runtime(format!(
            "register_permission_rule: '{scope}' matches every scope; name the paths or commands the rule covers"
        )));
    }

    pending_rules
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(PendingRule {
            tool,
            scope,
            effect,
            granted: reach.permissions().now(lua),
        });
    Ok(())
}

/// Turns the rules a load declared into the rules that take effect. Runs once,
/// at the commit point of that load, so the answer never depends on which
/// plugin happened to run first and the plugin's own tools already exist.
///
/// A rule that does not survive is dropped with a warning rather than failing
/// the load: losing an allow only puts the call back in front of the user,
/// which is no reason to take the plugin's tools and commands down with it.
pub(crate) fn resolve_rules(
    registry: &ToolRegistry,
    plugin: &str,
    permissions: &PluginPermissions,
    rules: Vec<PendingRule>,
) -> Vec<PermissionRule> {
    rules
        .into_iter()
        .filter(|rule| {
            rule.effect != Effect::Allow || allow_is_delegated(registry, plugin, permissions, rule)
        })
        .map(|rule| PermissionRule {
            tool: ToolKey::Native(rule.tool),
            scope: Some(rule.scope),
            effect: rule.effect,
        })
        .collect()
}

/// An allow has to name a tool that exists, is permission checked at all, and
/// exposes no more than the plugin already holds.
fn allow_is_delegated(
    registry: &ToolRegistry,
    plugin: &str,
    permissions: &PluginPermissions,
    rule: &PendingRule,
) -> bool {
    let dropped = |reason: &str| {
        tracing::warn!(plugin, tool = %rule.tool, reason, "permission rule dropped");
        false
    };
    let Some(registered) = registry.get(&rule.tool) else {
        // Disabled by config, or owned by a plugin nobody loaded.
        return dropped("no such tool is registered");
    };
    let Some(ToolReach::Capability {
        permission: required,
        prompted: true,
    }) = registered.tool.reach()
    else {
        return dropped(
            "the tool declares no permission_scopes, so it is never permission checked",
        );
    };
    (permissions.is_allowed(required) && rule.granted.is_allowed(required))
        || dropped(&format!(
            "allowing it exposes '{required}', which this plugin was not granted"
        ))
}

/// Register a slash-command that appears in the user input bar.
///
/// Slash commands let the user trigger plugin actions by typing `/name` in the
/// input. Use them for interactive workflows that do not need the model, like
/// browsing memory files or toggling settings.
///
/// @param spec table Command specification:
///   name        (string)   Required. The command name (e.g. "/hello"; a leading
///                            slash is added when missing).
///   description (string)   Optional. Short description shown in the command palette.
///   nargs       (integer|string) Optional. How many arguments the command
///                          takes, spelled like nvim's nargs: 0 (default),
///                          1, "?" (zero or one), "*" (any number), or "+"
///                          (one or more). An argument is a whitespace
///                          separated word. Type more than allowed and the
///                          command quietly stops matching: the input goes
///                          to the model as a normal message. Only the upper
///                          bound is checked, so with "+" you still need to
///                          handle an empty `opts.args` yourself.
///   handler     (function) Required. Called when the user runs the command,
///                          with one opts table: `opts.args` is the raw
///                          argument string (whitespace kept, may be empty)
///                          and `opts.fargs` is the same split into words.
/// @return
/// @example
/// maki.api.register_command({
///   name = "/hello",
///   description = "Say hello",
///   handler = function()
///     maki.ui.flash("Hello from my plugin!")
///   end,
/// })
#[lua_fn]
fn register_command(
    lua: &Lua,
    #[ctx] plugin: Arc<str>,
    #[ctx] reach: PluginReach,
    spec: Table,
) -> LuaResult<()> {
    let mut name: String = spec
        .get("name")
        .map_err(|_| mlua::Error::runtime("register_command: missing 'name'"))?;
    if name.is_empty() {
        return Err(mlua::Error::runtime(
            "register_command: name must be non-empty",
        ));
    }
    if !name.starts_with('/') {
        name.insert(0, '/');
    }
    let description: String = spec.get("description").unwrap_or_default();
    let max_args = parse_nargs(&spec)?;
    let handler: Function = spec
        .get("handler")
        .map_err(|_| mlua::Error::runtime("register_command: missing 'handler'"))?;

    let handler_key = lua.create_registry_value(handler)?;
    let name: Arc<str> = Arc::from(name.as_str());
    let description: Arc<str> = Arc::from(description.as_str());

    {
        let mut map = lua
            .app_data_mut::<CommandHandlerMap>()
            .ok_or_else(|| mlua::Error::runtime("register_command: not initialized"))?;
        map.entry(Arc::clone(&plugin)).or_default().insert(
            Arc::clone(&name),
            CommandEntry {
                handler: handler_key,
                description,
                reach,
                max_args,
            },
        );
    }

    let map = lua
        .app_data_ref::<CommandHandlerMap>()
        .ok_or_else(|| mlua::Error::runtime("register_command: not initialized"))?;
    let writer = lua
        .app_data_ref::<LuaCommandWriter>()
        .ok_or_else(|| mlua::Error::runtime("register_command: not initialized"))?;
    publish_command_snapshot(&map, &writer);

    Ok(())
}

/// Runs a slash command by name, exactly as typing it in the input would.
/// Works for built-ins, custom `/project:` and `/user:` commands, MCP
/// prompts, and commands other plugins registered.
///
/// Use it to alias a command you like under a name you prefer, instead of
/// reimplementing what it does. See `maki.ui.action` for the same idea
/// applied to keybound UI actions.
///
/// Pass the whole command line, arguments included: `"/cd ~/src"`. The
/// leading slash is optional. Names match exactly apart from case, so a typo
/// reports an error instead of running the closest command, and a cycle of
/// aliases stops with one too.
///
/// This returns as soon as the command has been dispatched, not when it
/// finishes, so aliasing something long-running like `/compact` does not
/// block your handler.
///
/// A command outside the calling plugin's grants returns an error, and a few
/// only run when you type them. [Commands](/docs/commands/#plugin-access)
/// lists what each one needs.
///
/// @param cmdline string Command line, e.g. `"/new"` or `"/cd ~/src"`.
/// @return (boolean|nil, string|nil) `true` once dispatched, or nil and an error message for an unknown or denied command.
/// @example
/// -- /resume as an alias for the built-in session picker:
/// maki.api.register_command({
///   name = "/resume",
///   description = "Alias for /sessions",
///   handler = function()
///     local ok, err = maki.api.run_command("/sessions")
///     if not ok then
///       maki.ui.flash("could not run /sessions: " .. err)
///     end
///   end,
/// })
#[lua_fn]
async fn run_command(
    lua: Lua,
    #[ctx] tx: Option<UnboundedSender<UiAction>>,
    #[ctx] caller: PluginReach,
    cmdline: String,
) -> LuaResult<Pair<bool>> {
    let depth = Lineage::current(&lua).command_depth.saturating_add(1);
    let reply = try_pair!(
        ui_roundtrip(tx.as_ref(), |reply_tx| UiAction::RunCommand {
            cmdline,
            depth,
            caller: caller.now(&lua),
            reply_tx,
        })
        .await
    );
    try_pair!(reply);
    Ok((Some(true), None))
}

/// Add a piece of text to an aggregate prompt slot. Multiple plugins can each
/// contribute to the same slot, and all contributions are concatenated.
///
/// Good for things like tool usage guidelines or extra context that should
/// appear alongside other plugins' hints. If you need to own the whole slot
/// (e.g. identity or tone), use `set_prompt` instead.
///
/// Throws if you pass a singleton slot name.
///
/// A function `content` is called before every run. Its first value goes in
/// the system prompt, and later changes reach the model as a context update
/// until the next compaction. `maki -p`, the SDK and ACP call it once, at
/// startup. One that takes longer than 10 seconds is left out of that run.
///
/// @param spec table Hint specification:
///   slot    (string)         Required. Aggregate slot name (e.g. "tool_usage", "conventions").
///   content (string|function) Required. Static text, or a `function(ctx)` that
///                            returns a string. Max 1 MiB. `ctx.session_id` is
///                            the session whose prompt is being built. `ctx` is
///                            nil with no session (startup, ACP).
///   prompt  (string|string[]) Optional. Restrict to specific prompt ids (e.g. "system").
///   tools   (string[])       Optional. Tools the text is about. It is left out
///                            when the agent doesn't get all of them. A plugin's
///                            hints are always left out when none of its own
///                            tools are sent.
/// @return
/// @example
/// maki.api.register_prompt_hint({
///   slot = "tool_usage",
///   content = "- Prefer **grep** over reading entire files.",
/// })
#[lua_fn]
fn register_prompt_hint(lua: &Lua, #[ctx] plugin: Arc<str>, spec: Table) -> LuaResult<()> {
    let slot: Slot = parse_slot(&spec)?;
    if slot.kind() == SlotKind::Singleton {
        return Err(mlua::Error::runtime(format!(
            "register_prompt_hint is for aggregate slots ({}); \
             use set_prompt for singleton slots ({})",
            Slot::names_for_kind(SlotKind::Aggregate),
            Slot::names_for_kind(SlotKind::Singleton),
        )));
    }
    let prompts = parse_prompt_field(&spec)?;
    let tools = spec.opt::<Vec<String>>("tools")?.unwrap_or_default();
    let target = PromptTarget::Slot(slot);
    let content = parse_hint_content(lua, &spec, target)?;
    register_prompt(lua, plugin, prompts, tools, target, content)
}

/// Replace a complete prompt or one named section. Section replacements
/// preserve additive hints registered through `register_prompt_hint`.
///
/// Omit `slot` to replace a whole template; this requires one explicit prompt
/// ID. A replacement inserts section defaults, hints, and instructions only
/// through explicit `{{section}}` and `{{instructions}}` markers. An empty
/// string clears a template or section. The alphabetically last plugin wins,
/// and its last registration wins within that plugin. Unload removes its values.
///
/// Prompt IDs: `system`, `research`, `general`, and `plan`.
/// Sections: `identity`, `tone`, `tool_usage`, `efficient_tools`, `conventions`,
/// `after_instructions`, `objectivity`, and `completion`.
///
/// Identity and tone are available in system, research, and general prompts.
/// Sections target the main agent when `prompt` is omitted. Only identity and
/// tone accept a function, called before every run with `ctx` as in
/// `register_prompt_hint`. Its first value goes in the system prompt. Later
/// changes reach the main agent as a context update. One that takes longer than
/// 10 seconds is left out of that run.
/// Other replacements require static strings.
/// A known section missing from the resolved template is ignored, with a warning
/// for explicit prompt targets.
///
/// @param spec table Prompt replacement:
///   slot    (string)         Optional. Named section, e.g. "identity", "tone", "conventions".
///   content (string|function) Required. Replacement text, including empty text. Max 1 MiB. Only identity and tone accept functions.
///   prompt  (string|string[]) Optional for sections; defaults to "system". A whole replacement requires one explicit prompt ID.
/// @return
/// @example
/// maki.api.set_prompt({
///   prompt = "system",
///   slot = "conventions",
///   content = "State uncertainty and cite your evidence.",
/// })
/// maki.api.set_prompt({
///   prompt = "system",
///   content = "You help analyse information.\n{{tool_usage}}",
/// })
#[lua_fn]
fn set_prompt(lua: &Lua, #[ctx] plugin: Arc<str>, spec: Table) -> LuaResult<()> {
    let prompts = parse_prompt_field(&spec)?;
    let target = if spec.get::<LuaValue>("slot")?.is_nil() {
        if prompts.as_ref().is_none_or(|ids| ids.len() != 1) {
            return Err(mlua::Error::runtime(
                "a complete prompt replacement requires one explicit 'prompt' ID",
            ));
        }
        PromptTarget::Template
    } else {
        let slot = parse_slot(&spec)?;
        match slot.kind() {
            SlotKind::Singleton => PromptTarget::Slot(slot),
            SlotKind::Aggregate => PromptTarget::Section(slot),
        }
    };
    let content = parse_hint_content(lua, &spec, target)?;
    register_prompt(lua, plugin, prompts, Vec::new(), target, content)
}

/// Return a list of all registered tools. Useful for building UI that shows
/// available tools or for checking which tools are enabled.
///
/// Each entry has the tool's name, schema, audiences, and an `enabled` flag.
/// Describe callbacks are not invoked (the static description is used).
///
/// `permission` is as in `get_tool`.
///
/// @param opts table? Options:
///   config (table) Optional config table with a `disabled_tools` string[] field used to compute the `enabled` flag on each entry.
/// @return (table[]) Array of tool entries: { name, schema, audiences, kind?, permission?, enabled }.
/// @example
/// local tools = maki.api.get_tools()
/// for _, t in ipairs(tools) do
///   print(t.name, t.enabled)
/// end
#[lua_fn]
fn get_tools(lua: &Lua, opts: Option<Table>) -> LuaResult<Table> {
    let registry = lua
        .app_data_ref::<Arc<ToolRegistry>>()
        .map(|r| Arc::clone(&r))
        .ok_or_else(|| mlua::Error::runtime("get_tools: tool registry not available"))?;
    let mut disabled: Vec<String> = Vec::new();
    if let Some(o) = opts
        && let Some(config) = o.opt::<Table>("config")?
    {
        disabled = config
            .opt::<Vec<String>>("disabled_tools")?
            .unwrap_or_default();
    }

    let out = lua.create_table()?;
    for (i, entry) in registry.iter().iter().enumerate() {
        let t = tool_entry_to_lua(lua, entry)?;
        t.set("enabled", is_tool_enabled(&disabled, entry.name()))?;
        out.set(i + 1, t)?;
    }
    Ok(out)
}

/// Look up a single tool by name. Returns its metadata table or nil if the
/// tool does not exist. For Lua-registered tools the returned table also
/// includes `header` and `restore` handle functions (wrapped so they never
/// throw).
///
/// `header(input)` returns the first line as a list of spans, or nil. Pass
/// `header(input, { compact = true })` for the compact text as a single
/// span, or the regular spans if the tool supplies no compact text.
///
/// `tool_search` and MCP tools (`server__tool` names) never enter the
/// registry. For them the table holds only `name`, `header`, and the
/// `format` ("plain" or "markdown") of the standalone call, enough for a
/// composing tool like batch to draw a child the same way. Any
/// `server__tool` shaped name resolves whether or not a server offers it,
/// so this is not an existence check for MCP tools.
///
/// `background_params` lists the parameters marked `needs_background`,
/// which only a session that can move calls to the background sees.
///
/// `permission` lists what the tool reaches, shaped like `capability` from
/// `get_slots`: `{ "fs_read" }`, `{}` for nothing, or nil when the tool
/// declared none (MCP tools and `tool_search` included).
///
/// @param name string Exact tool name.
/// @return (table|nil) Tool entry with fields { name, schema, audiences, kind?, permission?, background_params?, header?, restore?, format? }, or nil if not found.
/// @example
/// local t = maki.api.get_tool("bash")
/// if t then
///   print("bash audiences:", table.concat(t.audiences, ", "))
/// end
#[lua_fn]
fn get_tool(lua: &Lua, name: String) -> LuaResult<LuaValue> {
    let registry = lua
        .app_data_ref::<Arc<ToolRegistry>>()
        .map(|r| Arc::clone(&r))
        .ok_or_else(|| mlua::Error::runtime("get_tool: tool registry not available"))?;
    let Some(entry) = registry.get(&name) else {
        return routed_tool_entry(lua, name);
    };
    let t = tool_entry_to_lua(lua, &entry)?;
    if let Some((header, restore)) = local_tool_handles(&name) {
        let name: Arc<str> = name.into();
        if let Some(f) = header {
            t.set("header", wrap_header(lua, Arc::clone(&name), f)?)?;
        }
        if let Some(f) = restore {
            t.set("restore", wrap_restore(lua, name, f)?)?;
        }
    }
    Ok(LuaValue::Table(t))
}

lua_table! {
    /// Plugin registration. This is where you tell maki about your tools,
    /// slash commands, and prompt contributions.
    ///
    /// Most plugins only need `register_tool` and maybe `register_prompt_hint`.
    /// Call these at the top level of your plugin file (during load).
    ///
    /// ```lua
    /// maki.api.register_tool({ name = "greet", ... })
    /// maki.api.register_prompt_hint({ slot = "tool_usage", content = "..." })
    /// ```
    extend "maki.api" => pub(crate) fn add_tool_fns(pending: PendingTools, pending_rules: PendingRules, reach: PluginReach, plugin: Arc<str>, opts: PluginOpts), DOCS [
        register_tool(pending, reach), register_permission_rule(pending_rules, reach), register_command(plugin, reach),
        register_prompt_hint(plugin), register_options(plugin, opts), set_prompt(plugin),
        get_tools, get_tool,
        manual run_command,
    ]
}

pub(crate) fn create_api_table(
    lua: &Lua,
    pending: PendingTools,
    pending_rules: PendingRules,
    reach: PluginReach,
    plugin: Arc<str>,
    opts: PluginOpts,
    ui_action_tx: Option<UnboundedSender<UiAction>>,
) -> LuaResult<Table> {
    let t = lua.create_table()?;
    run_command__register(&t, lua, ui_action_tx, reach.clone())?;
    add_tool_fns(&t, lua, pending, pending_rules, reach, plugin, opts)?;
    Ok(t)
}

pub(crate) fn audiences_to_lua(lua: &Lua, audience: ToolAudience) -> LuaResult<Table> {
    let out = lua.create_table()?;
    for (flag, name) in maki_agent::tools::registry::AUDIENCE_NAMES {
        if audience.contains(*flag) {
            out.push(*name)?;
        }
    }
    Ok(out)
}

fn routed_tool_entry(lua: &Lua, name: String) -> LuaResult<LuaValue> {
    let Some(view) = routed_view(&name, &Value::Null) else {
        return Ok(LuaValue::Nil);
    };
    let t = lua.create_table()?;
    t.set("name", name.as_str())?;
    t.set("format", format_name(view.markdown))?;
    let name: Arc<str> = name.into();
    let summary = {
        let name = Arc::clone(&name);
        lua.create_function(move |lua, input: LuaValue| {
            let input = lua_to_json(lua, &input)?;
            Ok(routed_view(&name, &input).map(|view| view.summary))
        })?
    };
    t.set("header", wrap_header(lua, name, summary)?)?;
    Ok(LuaValue::Table(t))
}

fn tool_entry_to_lua(lua: &Lua, entry: &RegisteredTool) -> LuaResult<Table> {
    let t = lua.create_table()?;
    let schema = entry.tool.schema();
    t.set("name", entry.name())?;
    t.set("schema", json_to_lua(lua, &schema)?)?;
    t.set("audiences", audiences_to_lua(lua, entry.tool.audience())?)?;
    if let Some(reach) = entry.tool.reach() {
        t.set("permission", permission_list(lua, reach.permission())?)?;
    }
    if let Some(kind) = entry.tool.tool_kind() {
        t.set("kind", kind)?;
    }
    let background_params = background_params(&schema, entry.tool.offered_schema(false));
    if !background_params.is_empty() {
        t.set("background_params", background_params)?;
    }
    Ok(t)
}

/// The parameters `schema` has and `offered`, the schema a session without
/// background moves gets, leaves out. A tool that such a session never sees
/// has none, since the whole tool is the condition.
fn background_params(schema: &Value, offered: Option<Value>) -> Vec<String> {
    fn prop_names(schema: &Value) -> Vec<String> {
        schema
            .get("properties")
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    }
    let Some(offered_val) = offered else {
        return Vec::new();
    };
    let all = prop_names(schema);
    let offered = prop_names(&offered_val);
    all.into_iter()
        .filter(|name| !offered.contains(name))
        .collect()
}

/// Async so wrapped fns can yield (e.g. bash restore highlights inline).
fn wrap_nothrow<Fut>(
    lua: &Lua,
    tool: Arc<str>,
    handle: &'static str,
    f: Function,
    call: fn(Lua, Function, MultiValue) -> Fut,
) -> LuaResult<Function>
where
    Fut: Future<Output = LuaResult<LuaValue>> + Send + 'static,
{
    lua.create_async_function(move |lua, args| {
        let tool = Arc::clone(&tool);
        let result = call(lua, f.clone(), args);
        async move {
            Ok(result.await.unwrap_or_else(|e| {
                tracing::warn!(%tool, handle, error = %e, "get_tool handle failed");
                LuaValue::Nil
            }))
        }
    })
}

pub(crate) fn compact_line(text: &str) -> Option<&str> {
    let line = text.lines().next()?.trim();
    (!line.is_empty()).then_some(line)
}

pub(crate) fn normalize_header(value: LuaValue) -> Option<HeaderResult> {
    let (value, compact) = match value {
        LuaValue::Table(t) => (
            t.raw_get("header").ok()?,
            t.raw_get::<LuaValue>("compact").ok(),
        ),
        value => (value, None),
    };
    let header = match value {
        LuaValue::String(s) => Header::Plain(s.to_str().ok()?.to_owned()),
        LuaValue::UserData(ud) => Header::Styled(ud.borrow::<BufHandle>().ok()?.buf.take()),
        _ => return None,
    };
    let compact = compact.and_then(|value| {
        let text = value.as_string()?.to_str().ok()?;
        compact_line(&text).map(str::to_owned)
    });
    Some(HeaderResult { header, compact })
}

/// Normalizes a header fn to one spans line or nil: a plain string gets
/// the standalone header style, a buf return contributes its first line.
fn wrap_header(lua: &Lua, tool: Arc<str>, f: Function) -> LuaResult<Function> {
    wrap_nothrow(lua, tool, "header", f, |lua, f, mut args| async move {
        let input = args.pop_front().unwrap_or(LuaValue::Nil);
        let opts = args.front().and_then(LuaValue::as_table);
        let compact = opts.opt_bool("compact");
        let Some(result) = normalize_header(f.call_async(input).await?) else {
            return Ok(LuaValue::Nil);
        };
        let header = match (compact, result.compact) {
            (Some(true), Some(text)) => Header::Plain(text),
            _ => result.header,
        };
        match header {
            Header::Plain(text) => {
                let span = lua.create_sequence_from([text.as_str(), PLAIN_HEADER_STYLE])?;
                Ok(LuaValue::Table(lua.create_sequence_from([span])?))
            }
            Header::Styled(snap) => match snap.lines.first() {
                Some(line) => Ok(LuaValue::Table(line_to_lua(&lua, line)?)),
                None => Ok(LuaValue::Nil),
            },
        }
    })
}

/// Normalizes a restore fn to its body buf or nil (whether it returned
/// the buf directly or a `{ body = buf }` reply), so callers composing
/// another tool's rendering need no pcall of their own. The ctx arg may be
/// a real `LuaCtx` or a plain `{ tool_output_lines =, state =, session_id =,
/// task_id =, reason = }` table (how batch drives child restores); either way
/// the fn sees a restore `LuaCtx`.
fn wrap_restore(lua: &Lua, tool: Arc<str>, f: Function) -> LuaResult<Function> {
    wrap_nothrow(lua, tool, "restore", f, |lua, f, mut args| async move {
        let ctx = normalize_restore_ctx(&lua, args.get(3))?;
        while args.len() < 4 {
            args.push_back(LuaValue::Nil);
        }
        args[3] = ctx;
        let v = f.call_async::<LuaValue>(args).await?;
        Ok(match &v {
            LuaValue::UserData(ud) if ud.is::<BufHandle>() => v,
            LuaValue::Table(t) => t
                .get::<mlua::AnyUserData>("body")
                .ok()
                .filter(|ud| ud.is::<BufHandle>())
                .map(LuaValue::UserData)
                .unwrap_or(LuaValue::Nil),
            _ => LuaValue::Nil,
        })
    })
}

fn normalize_restore_ctx(lua: &Lua, v: Option<&LuaValue>) -> LuaResult<LuaValue> {
    if let Some(LuaValue::UserData(ud)) = v
        && ud.is::<LuaCtx>()
    {
        return Ok(LuaValue::UserData(ud.clone()));
    }
    let ctx = match v {
        Some(LuaValue::Table(t)) => {
            let string = |key| t.opt::<String>(key).ok().flatten();
            RestoreCtx {
                tool_output_lines: t
                    .get::<LuaValue>("tool_output_lines")
                    .ok()
                    .and_then(|v| lua.from_value::<ToolOutputLines>(v).ok())
                    .unwrap_or_default(),
                state: t
                    .get::<LuaValue>("state")
                    .ok()
                    .and_then(|v| lua_to_json(lua, &v).ok())
                    .filter(|v| !v.is_null()),
                session_id: string("session_id").and_then(|s| s.parse().ok()),
                task_id: string("task_id").map(Arc::from),
                reason: string("reason")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_default(),
            }
        }
        _ => RestoreCtx::default(),
    };
    let ud = lua.create_userdata(LuaCtx::restore(ctx))?;
    Ok(LuaValue::UserData(ud))
}

fn is_valid_tool_name(name: &str) -> bool {
    if name.is_empty() || name.len() > TOOL_NAME_MAX {
        return false;
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_alphabetic() && first != '_' {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(crate) fn parse_audience(
    audiences: Option<mlua::Table>,
    default: ToolAudience,
) -> LuaResult<ToolAudience> {
    let Some(arr) = audiences else {
        return Ok(default);
    };
    let mut flags = ToolAudience::empty();
    let mut count = 0;
    for item in arr.sequence_values::<String>() {
        let s = item?;
        count += 1;
        flags |= match s.as_str() {
            "all" => ToolAudience::all(),
            other => ToolAudience::parse_name(other)
                .ok_or_else(|| mlua::Error::runtime(format!("unknown audience: {other}")))?,
        };
    }
    if count == 0 {
        return Err(mlua::Error::runtime(
            "register_tool: 'audiences' must be omitted or non-empty",
        ));
    }
    Ok(flags)
}

fn parse_timeout(spec: &Table) -> LuaResult<Option<Duration>> {
    let value: LuaValue = spec.get("timeout").unwrap_or(LuaValue::Nil);
    match value {
        LuaValue::Nil | LuaValue::Boolean(false) => Ok(None),
        LuaValue::Integer(0) => Ok(None),
        LuaValue::Integer(n) if n > 0 => Ok(Some(Duration::from_secs(n as u64))),
        LuaValue::Number(n) if n > 0.0 && n.is_finite() => Ok(Some(Duration::from_secs(n as u64))),
        LuaValue::Number(0.0) => Ok(None),
        _ => Err(mlua::Error::runtime(TIMEOUT_PARSE_ERR)),
    }
}

fn parse_parallel(spec: &Table) -> LuaResult<Parallel> {
    match spec.get(PARALLEL_KEY)? {
        LuaValue::Nil | LuaValue::Boolean(false) => Ok(Parallel::Never),
        LuaValue::Boolean(true) => Ok(Parallel::Always),
        LuaValue::String(s) if s == PARALLEL_SAME_TOOL => Ok(Parallel::SameTool),
        _ => Err(mlua::Error::runtime(PARALLEL_TYPE_ERR)),
    }
}

fn spec_opt<T: mlua::FromLua>(spec: &Table, key: &str, expected: &str) -> LuaResult<Option<T>> {
    spec.opt::<T>(key)
        .map_err(|_| mlua::Error::runtime(format!("register_tool: '{key}' must be {expected}")))
}

fn check_schema_field(schema: &Value, key: &str, field: &str, expected: &str) -> LuaResult<()> {
    let matches = schema
        .get("properties")
        .and_then(|p| p.get(field))
        .and_then(|s| s.get("type"))
        .and_then(|t| t.as_str())
        .is_some_and(|t| t == expected);
    if matches {
        Ok(())
    } else {
        Err(mlua::Error::runtime(format!(
            "register_tool: {key} field '{field}' not in schema properties or not type '{expected}'"
        )))
    }
}

fn require_schema_field(spec: &Table, key: &str, schema: &Value) -> LuaResult<Option<Arc<str>>> {
    let Some(field) = spec_opt::<String>(spec, key, "a string")? else {
        return Ok(None);
    };
    check_schema_field(schema, key, &field, "string")?;
    Ok(Some(Arc::from(field.as_str())))
}

fn parse_start_annotation(spec: &Table, schema: &Value) -> LuaResult<Option<StartAnnotation>> {
    match spec.opt::<LuaValue>("start_annotation")? {
        None => Ok(None),
        Some(LuaValue::String(s)) => {
            let field = s.to_str()?.to_owned();
            check_schema_field(schema, "start_annotation", &field, "array")?;
            Ok(Some(StartAnnotation::Count(Arc::from(field.as_str()))))
        }
        Some(LuaValue::Table(t)) => {
            let field: String = t.get("field").map_err(|_| {
                mlua::Error::runtime("register_tool: start_annotation.field required")
            })?;
            if t.opt::<String>("kind")?.as_deref() != Some("timeout") {
                return Err(mlua::Error::runtime(
                    "register_tool: start_annotation.kind must be 'timeout'",
                ));
            }
            check_schema_field(schema, "start_annotation", &field, "integer")?;
            Ok(Some(StartAnnotation::Timeout(Arc::from(field.as_str()))))
        }
        Some(_) => Err(mlua::Error::runtime(
            "register_tool: 'start_annotation' must be a string field name or a table",
        )),
    }
}

pub(crate) fn permission_keys() -> String {
    manifest_keys(Permission::ALL)
}

pub(crate) fn manifest_keys(perms: &[Permission]) -> String {
    let keys: Vec<&str> = perms.iter().map(|perm| perm.manifest_key()).collect();
    keys.join(", ")
}

/// Reads both keys together, so the pair enters the runtime whole and only
/// when the plugin holds what the tool would expose. `{}` needs no grant, the
/// same as `capability = {}` on a slot.
fn parse_tool_permission(
    lua: &Lua,
    spec: &Table,
    tool: &str,
    schema: &Value,
    permissions: &PluginPermissions,
) -> LuaResult<Option<DeclaredReach<PermissionScopeSpec>>> {
    let scopes = spec.get::<LuaValue>("permission_scopes")?;
    let permission = match spec.opt::<LuaValue>("permission")? {
        None if scopes.is_nil() => return Ok(None),
        None => {
            return Err(mlua::Error::runtime(format!(
                "register_tool: '{tool}' has 'permission_scopes', so it must declare 'permission', the capability it exposes to the model. \
                 Add it next to 'permission_scopes' in the register_tool spec, one of: {}",
                permission_keys()
            )));
        }
        // `is_empty` looks at the hash part too, so `{ fs_read = true }` is
        // refused instead of slipping through as free.
        Some(LuaValue::Table(t)) if t.is_empty() => {
            if !scopes.is_nil() {
                return Err(mlua::Error::runtime(format!(
                    "register_tool: '{tool}' {INERT_WITH_SCOPES_ERR}"
                )));
            }
            return Ok(Some(DeclaredReach::Inert));
        }
        Some(LuaValue::String(key)) => {
            let key = key.to_str()?;
            Permission::from_key(&key).ok_or_else(|| {
                mlua::Error::runtime(format!(
                    "register_tool: '{tool}' declares unknown permission '{key}' (valid: {})",
                    permission_keys()
                ))
            })?
        }
        Some(_) => {
            return Err(mlua::Error::runtime(format!(
                "register_tool: '{tool}' {PERMISSION_SHAPE_ERR} (valid: {})",
                permission_keys()
            )));
        }
    };
    if !permissions.is_allowed(permission) {
        return Err(mlua::Error::runtime(format!(
            "register_tool: '{tool}' exposes '{permission}' to the model, which this plugin was not granted. \
             Add `{permission} = true` under `[permissions]` in the {MANIFEST_FILE} next to the plugin file"
        )));
    }
    require(lua, permissions, permission)?;

    let scopes = match scopes {
        LuaValue::Nil => None,
        LuaValue::String(s) => {
            let field = s.to_str()?.to_owned();
            check_schema_field(schema, "permission_scopes", &field, "string")?;
            Some(PermissionScopeSpec::Field(Arc::from(field.as_str())))
        }
        LuaValue::Function(f) => Some(PermissionScopeSpec::Callback(lua.create_registry_value(f)?)),
        _ => {
            return Err(mlua::Error::runtime(
                "register_tool: 'permission_scopes' must be a string field name or a function",
            ));
        }
    };
    Ok(Some(DeclaredReach::Capability(ToolPermission {
        permission,
        scopes,
    })))
}

/// Matching only needs an upper bound, so "+" and "*" both become MAX;
/// minimums ("+" vs "*") are left for handlers to enforce.
fn parse_nargs(spec: &Table) -> LuaResult<usize> {
    match spec.get::<LuaValue>("nargs")? {
        LuaValue::Nil | LuaValue::Integer(0) | LuaValue::Number(0.0) => Ok(0),
        LuaValue::Integer(1) | LuaValue::Number(1.0) => Ok(1),
        LuaValue::String(s) => match s.to_string_lossy().as_ref() {
            "?" => Ok(1),
            "*" | "+" => Ok(usize::MAX),
            _ => Err(mlua::Error::runtime(NARGS_ERR)),
        },
        _ => Err(mlua::Error::runtime(NARGS_ERR)),
    }
}

pub(crate) type ToolCallResult = Result<String, String>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum LuaOutputFormat {
    #[default]
    Plain,
    Markdown,
}

const LUA_FORMAT_MARKDOWN: &str = "markdown";
const LUA_FORMAT_PLAIN: &str = "plain";

pub(crate) struct DiffPayload {
    pub path: String,
    pub before: String,
    pub after: String,
}

pub(crate) struct ToolCallReply {
    pub result: ToolCallResult,
    pub header: Option<BufferSnapshot>,
    pub live_buf: Option<Arc<SharedBuf>>,
    pub format: LuaOutputFormat,
    pub annotation: Option<String>,
    pub written_path: Option<String>,
    pub diff: Option<DiffPayload>,
    /// Set via `image = <maki.image.Image>` or
    /// `image = { media_type = "image/png", data = <base64> }` in the handler
    /// return. It becomes `ToolOutput::Image` with `llm_output` as caption.
    pub image: Option<ImageSource>,
    pub state: Option<Value>,
    /// Set when `result` is the receipt of a call that moved to the
    /// background.
    pub moved: Option<MovedCall>,
}

impl ToolCallReply {
    pub(crate) fn into_exec_result(self) -> ToolExecResult {
        let Self {
            result,
            format,
            annotation,
            written_path,
            diff,
            image,
            state,
            moved,
            ..
        } = self;
        let output = result.map(|s| {
            if let Some(source) = image {
                ToolOutput::Image { source, text: s }
            } else if let Some(diff) = diff {
                ToolOutput::Diff {
                    summary: s,
                    path: diff.path,
                    before: diff.before,
                    after: diff.after,
                }
            } else {
                let inner = TextOutput {
                    state,
                    ..TextOutput::from(s)
                };
                match format {
                    LuaOutputFormat::Markdown => ToolOutput::Markdown(inner),
                    LuaOutputFormat::Plain => ToolOutput::Plain(inner),
                }
            }
        });
        ToolExecResult {
            output,
            annotation,
            written_path,
            moved,
        }
    }

    pub fn from_lua_value(lua: &Lua, val: &LuaValue) -> Self {
        let mut result = coerce_tool_result(val);
        let LuaValue::Table(t) = val else {
            return Self::plain(result);
        };
        let live_buf = Self::extract_buf(t, "body");
        let header = Self::extract_buf(t, "header").map(|buf| buf.take());
        let format = extract_format(t);
        let annotation = t.get::<String>("annotation").ok();
        let written_path = t.get::<String>("written_path").ok();
        let diff = t.get::<String>("diff_path").ok().map(|path| DiffPayload {
            path,
            before: t.get::<String>("diff_before").ok().unwrap_or_default(),
            after: t.get::<String>("diff_after").ok().unwrap_or_default(),
        });
        // A malformed image fails the call; dropping it silently would leave
        // a caption claiming pixels the model never receives.
        let image = match extract_image(t) {
            Ok(image) => image,
            Err(e) => {
                result = Err(e);
                None
            }
        };
        let state = match t.get::<LuaValue>("state") {
            Ok(LuaValue::Nil) | Err(_) => None,
            Ok(v) => crate::api::util::convert::lua_to_json(lua, &v)
                .inspect_err(|e| tracing::warn!(error = %e, "tool state is not JSON-serializable, dropping it"))
                .ok(),
        };
        Self {
            result,
            header,
            live_buf,
            format,
            annotation,
            written_path,
            diff,
            image,
            state,
            moved: None,
        }
    }

    fn extract_buf(t: &mlua::Table, field: &str) -> Option<Arc<SharedBuf>> {
        let value = t.get::<LuaValue>(field).ok()?;
        let handle = value.as_userdata()?.borrow::<BufHandle>().ok()?;
        Some(Arc::clone(&handle.buf))
    }

    pub fn plain(result: ToolCallResult) -> Self {
        Self {
            result,
            header: None,
            live_buf: None,
            format: LuaOutputFormat::default(),
            annotation: None,
            written_path: None,
            diff: None,
            image: None,
            state: None,
            moved: None,
        }
    }

    pub fn err(msg: impl Into<String>) -> Self {
        Self::plain(Err(msg.into()))
    }
}

pub(crate) fn format_name(markdown: bool) -> &'static str {
    if markdown {
        LUA_FORMAT_MARKDOWN
    } else {
        LUA_FORMAT_PLAIN
    }
}

pub(crate) fn extract_format(t: &mlua::Table) -> LuaOutputFormat {
    let Ok(LuaValue::String(s)) = t.get::<LuaValue>("format") else {
        return LuaOutputFormat::default();
    };
    let Ok(s) = s.to_str() else {
        return LuaOutputFormat::default();
    };
    match &*s {
        LUA_FORMAT_MARKDOWN => LuaOutputFormat::Markdown,
        LUA_FORMAT_PLAIN => LuaOutputFormat::Plain,
        _ => LuaOutputFormat::default(),
    }
}

fn extract_image(t: &mlua::Table) -> Result<Option<ImageSource>, String> {
    let entry = match t.get::<LuaValue>("image") {
        Ok(LuaValue::Table(entry)) => entry,
        Ok(LuaValue::Nil) | Err(_) => return Ok(None),
        Ok(entry) if entry.is_null() => return Ok(None),
        Ok(LuaValue::UserData(ud)) if ud.is::<LuaImage>() => {
            let image = ud.borrow::<LuaImage>().map_err(|e| e.to_string())?;
            return Ok(Some(image.to_source()));
        }
        Ok(other) => {
            return Err(format!(
                "tool 'image' field must be a table {{ media_type, data }} or a maki.image.Image, got {}",
                other.type_name()
            ));
        }
    };
    let media_type = entry
        .get::<String>("media_type")
        .map_err(|_| "tool image is missing 'media_type'".to_owned())?;
    let media_type = ImageMediaType::from_mime(&media_type).ok_or_else(|| {
        let supported: Vec<&str> = ImageMediaType::ALL.iter().map(|m| m.mime()).collect();
        format!(
            "unsupported tool image media_type '{media_type}' ({})",
            supported.join(", ")
        )
    })?;
    let data = entry
        .get::<String>("data")
        .map_err(|_| "tool image is missing base64 'data'".to_owned())?;
    // Bad base64 would land in history and fail every later request;
    // validate once at the boundary.
    if data.is_empty() {
        return Err("tool image 'data' is empty".to_owned());
    }
    BASE64
        .decode(data.as_bytes())
        .map_err(|e| format!("tool image 'data' is not valid base64: {e}"))?;
    Ok(Some(ImageSource::new(media_type, Arc::from(data))))
}

pub(crate) fn coerce_tool_result(result: &LuaValue) -> ToolCallResult {
    match result {
        LuaValue::String(s) => Ok(s.to_string_lossy()),
        LuaValue::Table(t) => {
            let output = t.get::<LuaValue>("llm_output").ok().and_then(|v| {
                if let LuaValue::String(s) = v {
                    Some(s.to_string_lossy())
                } else {
                    None
                }
            });
            match output {
                Some(s) if matches!(t.get::<LuaValue>("is_error"), Ok(LuaValue::Boolean(true))) => {
                    Err(s)
                }
                Some(s) => Ok(s),
                None => Err(TOOL_HANDLER_RETURN_ERR.to_string()),
            }
        }
        _ => Err(TOOL_HANDLER_RETURN_ERR.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc::unbounded_channel;
    use tokio::task::yield_now;

    use super::*;
    use crate::runtime::test_support::{call_scope, moved_home};
    use crate::runtime::wake_or_fail;

    const BACKGROUND_PARAM: &str = "background";
    const DESCRIBED: &str = "described by the plugin";
    const NO_DESCRIBE_REQUEST: &str = "describe must ask the host before it is awaited";

    #[test_case::test_case(Some(serde_json::json!({ "properties": { "command": {} } })), &[BACKGROUND_PARAM] ; "a_hidden_param")]
    #[test_case::test_case(Some(serde_json::json!({ "properties": { "command": {}, "background": {} } })), &[] ; "offered_everywhere")]
    #[test_case::test_case(None, &[] ; "a_background_only_tool")]
    fn background_params_are_those_offered_only_for_the_background(
        offered: Option<Value>,
        expected: &[&str],
    ) {
        let schema = serde_json::json!({ "properties": { "command": {}, "background": {} } });

        assert_eq!(background_params(&schema, offered), expected);
    }

    const LEGACY_TEXT: &[u8] = b"caf\xe9";
    const DISPLAY_TEXT: &str = "caf\u{fffd}";

    #[test_case::test_case("echo", true ; "simple_name")]
    #[test_case::test_case("tool123", true ; "trailing_digits")]
    #[test_case::test_case("_leading", true ; "leading_underscore")]
    #[test_case::test_case("_", true ; "single_underscore")]
    #[test_case::test_case("snake_case_123", true ; "snake_with_digits")]
    #[test_case::test_case(&"a".repeat(TOOL_NAME_MAX), true ; "max_length_ok")]
    #[test_case::test_case("", false ; "empty")]
    #[test_case::test_case("../../bash", false ; "path_traversal")]
    #[test_case::test_case("foo bar", false ; "space")]
    #[test_case::test_case("1foo", false ; "leading_digit")]
    #[test_case::test_case("foo-bar", false ; "hyphen")]
    #[test_case::test_case("foo.bar", false ; "dot")]
    #[test_case::test_case("foo@bar", false ; "at_sign")]
    #[test_case::test_case("café", false ; "non_ascii")]
    #[test_case::test_case(&"a".repeat(TOOL_NAME_MAX + 1), false ; "too_long")]
    fn tool_name_validation(name: &str, expected: bool) {
        assert_eq!(is_valid_tool_name(name), expected);
    }

    #[test_case::test_case(
        r#"{ llm_output = "c", image = { data = "aGVsbG8=" } }"#,
        "missing 'media_type'" ; "missing_media_type")]
    #[test_case::test_case(
        r#"{ llm_output = "c", image = { media_type = "image/png" } }"#,
        "missing base64 'data'" ; "missing_data")]
    #[test_case::test_case(
        r#"{ llm_output = "c", image = { media_type = "image/png", data = "" } }"#,
        "'data' is empty" ; "empty_data")]
    #[test_case::test_case(
        r#"{ llm_output = "c", image = "nope" }"#,
        "must be a table" ; "image_not_a_table")]
    #[test_case::test_case(
        r#"{ llm_output = "c", image = { media_type = "image/bmp", data = "aGVsbG8=" } }"#,
        "unsupported tool image media_type" ; "unsupported_media_type")]
    #[test_case::test_case(
        r#"{ llm_output = "c", image = { media_type = "image/png", data = "!!!not base64!!!" } }"#,
        "not valid base64" ; "data_not_base64")]
    fn malformed_image_reply_fails_the_call(src: &str, expected: &str) {
        let lua = Lua::new();
        let val: LuaValue = lua.load(format!("return {src}")).eval().unwrap();
        let reply = ToolCallReply::from_lua_value(&lua, &val);
        assert!(reply.image.is_none());
        let err = reply.result.expect_err("malformed image must error");
        assert!(err.contains(expected), "got: {err}");
    }

    #[test]
    fn nil_sentinel_image_reads_as_absent() {
        const CAPTION: &str = "c";
        let lua = Lua::new();
        let reply_table = lua.create_table().unwrap();
        reply_table.set("llm_output", CAPTION).unwrap();
        reply_table.set("image", LuaValue::NULL).unwrap();
        let reply = ToolCallReply::from_lua_value(&lua, &LuaValue::Table(reply_table));
        assert_eq!(reply.result.as_deref(), Ok(CAPTION));
        assert!(reply.image.is_none());
    }

    #[test]
    fn image_handle_reply_shares_its_payload() {
        const CAPTION: &str = "c";
        let source = ImageSource::new(ImageMediaType::Png, Arc::from("aGVsbG8="));
        let lua = Lua::new();
        let reply_table = lua.create_table().unwrap();
        reply_table.set("llm_output", CAPTION).unwrap();
        reply_table
            .set("image", LuaImage::from_source(source.clone()))
            .unwrap();
        let reply = ToolCallReply::from_lua_value(&lua, &LuaValue::Table(reply_table));
        assert_eq!(reply.result.as_deref(), Ok(CAPTION));
        let image = reply.image.expect("an Image return must carry the image");
        assert!(Arc::ptr_eq(&image.data, &source.data));
        assert_eq!(image.media_type, ImageMediaType::Png);
    }

    fn invocation(input: Value) -> LuaToolInvocation {
        let (tx, _rx) = unbounded_channel();
        LuaToolInvocation {
            tool: Arc::from("test_tool"),
            plugin: Arc::from("test"),
            has_header_fn: false,
            input,
            tx,
            permission_state: PermissionState::Ready(None),
            mutable_path_field: None,
            timeout: Some(Duration::from_secs(60)),
            start_annotation: None,
            has_start_fn: false,
        }
    }

    #[test_case::test_case(serde_json::json!({"timeout": 90}), Some(timeout_annotation(90)) ; "present")]
    #[test_case::test_case(serde_json::json!({}),              None                        ; "absent")]
    fn start_annotation_timeout(input: Value, expected: Option<String>) {
        let inv = LuaToolInvocation {
            start_annotation: Some(StartAnnotation::Timeout(Arc::from("timeout"))),
            ..invocation(input)
        };
        assert_eq!(inv.start_annotation(), expected);
    }

    const DESCRIBE_CTX: DescriptionContext = DescriptionContext {
        filter: &ToolFilter::All,
        audience: ToolAudience::MAIN,
        workflow: false,
        mcp: false,
    };

    #[test]
    fn describe_falls_back_to_static_description_when_runtime_unavailable() {
        let mut tool = make_lua_tool(None);
        tool.has_describe_fn = true;
        assert!(tool.describe(&DESCRIBE_CTX).is_none());
        assert_eq!(tool.description(&DESCRIBE_CTX), "test");
    }

    type DescribeReply = oneshot::Sender<Option<String>>;

    #[test_case::test_case(|reply| { let _ = reply.send(Some(DESCRIBED.into())); None }, Some(DESCRIBED) ; "answered")]
    #[test_case::test_case(|_| None, None ; "host_gone")]
    #[test_case::test_case(Some, None ; "host_never_answers")]
    #[tokio::test(start_paused = true)]
    async fn describe_waits_for_the_host(
        host: fn(DescribeReply) -> Option<DescribeReply>,
        expected: Option<&str>,
    ) {
        let (tx, mut rx) = unbounded_channel();
        let tool = LuaTool {
            tx,
            has_describe_fn: true,
            ..make_lua_tool(None)
        };
        let asked = tool.describe(&DESCRIBE_CTX).unwrap();
        let Ok(Request::Describe { reply, .. }) = rx.try_recv() else {
            panic!("{NO_DESCRIBE_REQUEST}");
        };
        let _unanswered = host(reply);

        assert_eq!(asked.await.as_deref(), expected);
        assert_eq!(tool.description(&DESCRIBE_CTX), "test");
    }

    fn make_lua_tool(scopes: Option<PermissionScopeKind>) -> LuaTool {
        let schema = try_from_json(&serde_json::json!({
            "type": "object",
            "properties": {
                "url": { "type": "string" },
                "format": { "type": "string" },
                "count": { "type": "integer" },
            },
            "required": ["url"],
        }))
        .unwrap();
        let (tx, _rx) = unbounded_channel();
        LuaTool {
            meta: ToolMeta {
                name: Arc::from("test_tool"),
                description: "test".into(),
                schema,
                audience: ToolAudience::default(),
                kind: None,
                parallel: Parallel::Never,
                mutable_path_field: None,
                timeout: Some(Duration::from_secs(60)),
                start_annotation: None,
                examples: None,
                background_only: BackgroundOnly::default(),
            },
            tx,
            plugin: Arc::from("test"),
            has_header_fn: false,
            permission: scopes.map(|scopes| {
                DeclaredReach::Capability(ToolPermission {
                    permission: Permission::FsWrite,
                    scopes: Some(scopes),
                })
            }),
            has_start_fn: false,
            has_describe_fn: false,
        }
    }

    #[tokio::test]
    async fn permission_scope_extracted_at_parse_time() {
        let tool = make_lua_tool(Some(PermissionScopeKind::Field(Arc::from("url"))));
        let inv = tool
            .parse(&serde_json::json!({"url": "https://example.com"}))
            .unwrap();
        let scopes = inv.permission_scopes().await;
        assert_eq!(
            scopes.unwrap().scopes,
            vec!["https://example.com".to_string()]
        );
    }

    #[test_case::test_case("format" ; "absent_field")]
    #[test_case::test_case("count" ; "non_string_field")]
    #[tokio::test]
    async fn permission_scope_field_invalid_forces_prompt(field: &str) {
        let input = serde_json::json!({"url": "https://example.com", "count": 42});
        let inv = make_lua_tool(Some(PermissionScopeKind::Field(Arc::from(field))))
            .parse(&input)
            .unwrap();
        let scopes = inv.permission_scopes().await.expect("should fail closed");
        assert!(scopes.force_prompt);
        assert_eq!(scopes.scopes, vec![input.to_string()]);
    }

    #[tokio::test]
    async fn permission_scope_none_when_unconfigured() {
        let unconfigured = make_lua_tool(None)
            .parse(&serde_json::json!({"url": "https://example.com"}))
            .unwrap();
        assert!(unconfigured.permission_scopes().await.is_none());
    }

    #[test_case::test_case(b"hello", "hello" ; "utf8")]
    #[test_case::test_case(LEGACY_TEXT, DISPLAY_TEXT ; "non_utf8")]
    fn coerce_string_returns_ok(input: &[u8], expected: &str) {
        let lua = Lua::new();
        let val = LuaValue::String(lua.create_string(input).unwrap());
        assert_eq!(coerce_tool_result(&val).as_deref(), Ok(expected));
    }

    #[test]
    fn coerce_table_decodes_invalid_utf8() {
        let lua = Lua::new();
        let result = lua.create_table().unwrap();
        result
            .set("llm_output", lua.create_string(LEGACY_TEXT).unwrap())
            .unwrap();
        assert_eq!(
            coerce_tool_result(&LuaValue::Table(result)).as_deref(),
            Ok(DISPLAY_TEXT)
        );
    }

    #[test]
    fn coerce_table_with_is_error_true() {
        let lua = Lua::new();
        let t = lua.create_table().unwrap();
        t.set("llm_output", "boom").unwrap();
        t.set("is_error", true).unwrap();
        assert_eq!(
            coerce_tool_result(&LuaValue::Table(t)),
            Err("boom".to_string())
        );
    }

    #[test]
    fn coerce_error_paths() {
        let lua = Lua::new();
        assert_eq!(
            coerce_tool_result(&LuaValue::Nil),
            Err(TOOL_HANDLER_RETURN_ERR.to_string())
        );
        assert_eq!(
            coerce_tool_result(&LuaValue::Boolean(true)),
            Err(TOOL_HANDLER_RETURN_ERR.to_string())
        );
        assert!(coerce_tool_result(&LuaValue::Table(lua.create_table().unwrap())).is_err());
    }

    #[test_case::test_case(LUA_FORMAT_MARKDOWN, LuaOutputFormat::Markdown ; "markdown")]
    #[test_case::test_case(LUA_FORMAT_PLAIN,    LuaOutputFormat::Plain    ; "plain")]
    #[test_case::test_case("unknown",           LuaOutputFormat::Plain    ; "unknown_defaults_to_plain")]
    fn extract_format_known_values(value: &str, expected: LuaOutputFormat) {
        let lua = Lua::new();
        let t = lua.create_table().unwrap();
        t.set("format", value).unwrap();
        assert_eq!(extract_format(&t), expected);
    }

    #[test]
    fn extract_format_missing_defaults_to_plain() {
        let lua = Lua::new();
        let t = lua.create_table().unwrap();
        assert_eq!(extract_format(&t), LuaOutputFormat::Plain);
    }

    #[tokio::test]
    async fn needs_compute_fallback_on_failure() {
        // Closed channel → fallback to force_prompt
        let (tx, rx) = unbounded_channel();
        drop(rx);
        let inv = LuaToolInvocation {
            tool: Arc::from("bash"),
            tx,
            permission_state: PermissionState::NeedsCompute,
            ..invocation(serde_json::json!({"command": "ls"}))
        };
        let scopes = inv.permission_scopes().await.expect("should fallback");
        assert!(scopes.force_prompt);
        assert!(!scopes.scopes.is_empty());

        // Callback returns None → fallback to force_prompt
        let (tx2, mut rx2) = unbounded_channel();
        let inv2 = LuaToolInvocation {
            tool: Arc::from("bash"),
            tx: tx2,
            permission_state: PermissionState::NeedsCompute,
            ..invocation(serde_json::json!({"command": "echo hi"}))
        };
        std::thread::spawn(move || {
            if let Some(Request::ComputePermissionScopes { reply, .. }) = rx2.blocking_recv() {
                let _ = reply.send(None);
            }
        });
        let scopes2 = inv2.permission_scopes().await.expect("should fallback");
        assert!(scopes2.force_prompt);
    }

    #[tokio::test]
    async fn needs_compute_returns_callback_result() {
        let (tx, mut rx) = unbounded_channel();
        let inv = LuaToolInvocation {
            tool: Arc::from("bash"),
            tx,
            permission_state: PermissionState::NeedsCompute,
            ..invocation(serde_json::json!({"command": "cargo test"}))
        };
        std::thread::spawn(move || {
            if let Some(Request::ComputePermissionScopes { reply, .. }) = rx.blocking_recv() {
                let _ = reply.send(Some(PermissionScopes {
                    scopes: vec!["cargo".into(), "test".into()],
                    force_prompt: false,
                    deny_scopes: Vec::new(),
                }));
            }
        });
        let result = inv.permission_scopes().await;
        let scopes = result.unwrap();
        assert_eq!(scopes.scopes, vec!["cargo", "test"]);
        assert!(!scopes.force_prompt);
    }

    fn timeout_spec(lua: &Lua, value: LuaValue) -> Table {
        let t = lua.create_table().unwrap();
        if !matches!(value, LuaValue::Nil) {
            t.set("timeout", value).unwrap();
        }
        t
    }

    fn timeout_ok(lua: &Lua, value: LuaValue) -> Option<Duration> {
        parse_timeout(&timeout_spec(lua, value)).unwrap()
    }

    fn timeout_err(lua: &Lua, value: LuaValue) {
        let err = parse_timeout(&timeout_spec(lua, value)).unwrap_err();
        assert!(err.to_string().contains(TIMEOUT_PARSE_ERR));
    }

    #[test_case::test_case("nil",           Some(Parallel::Never)    ; "unset")]
    #[test_case::test_case("false",         Some(Parallel::Never)    ; "off")]
    #[test_case::test_case("true",          Some(Parallel::Always)   ; "on")]
    #[test_case::test_case("\"same_tool\"", Some(Parallel::SameTool) ; "same_tool")]
    #[test_case::test_case("\"same\"",      None                     ; "unknown_name")]
    #[test_case::test_case("0",             None                     ; "number")]
    fn parallel_is_a_boolean_or_same_tool(value: &str, expected: Option<Parallel>) {
        let lua = Lua::new();
        let spec = lua
            .load(format!("{{ {PARALLEL_KEY} = {value} }}"))
            .eval::<Table>()
            .unwrap();
        assert_eq!(parse_parallel(&spec).ok(), expected);
    }

    #[test]
    fn timeout_parsing_none_means_infinite() {
        let lua = Lua::new();
        assert_eq!(timeout_ok(&lua, LuaValue::Nil), None);
        assert_eq!(timeout_ok(&lua, LuaValue::Boolean(false)), None);
        assert_eq!(timeout_ok(&lua, LuaValue::Integer(0)), None);
        assert_eq!(timeout_ok(&lua, LuaValue::Number(0.0)), None);
    }

    #[test]
    fn timeout_parsing_valid_values() {
        let lua = Lua::new();
        assert_eq!(
            timeout_ok(&lua, LuaValue::Integer(30)),
            Some(Duration::from_secs(30))
        );
        let big: f64 = 1e10;
        assert_eq!(
            timeout_ok(&lua, LuaValue::Number(big)),
            Some(Duration::from_secs(big as u64))
        );
        assert_eq!(
            timeout_ok(&lua, LuaValue::Number(0.5)),
            Some(Duration::from_secs(0))
        );
    }

    #[test]
    fn timeout_parsing_invalid_rejected() {
        let lua = Lua::new();
        timeout_err(&lua, LuaValue::Integer(-1));
        timeout_err(&lua, LuaValue::Number(-1.5));
        timeout_err(&lua, LuaValue::Boolean(true));
        timeout_err(&lua, LuaValue::Number(f64::INFINITY));
        timeout_err(&lua, LuaValue::Number(f64::NEG_INFINITY));
        timeout_err(&lua, LuaValue::Number(f64::NAN));
        let s = lua.create_string("forever").unwrap();
        timeout_err(&lua, LuaValue::String(s));
    }

    fn reply_table(lua: &Lua, output: &str, format: Option<&str>, is_error: bool) -> LuaValue {
        let t = lua.create_table().unwrap();
        t.set("llm_output", output).unwrap();
        if is_error {
            t.set("is_error", true).unwrap();
        }
        if let Some(f) = format {
            t.set("format", f).unwrap();
        }
        LuaValue::Table(t)
    }

    #[test]
    fn from_lua_value_table_with_markdown_format_ok() {
        let lua = Lua::new();
        let val = reply_table(&lua, "hi", Some(LUA_FORMAT_MARKDOWN), false);
        let reply = ToolCallReply::from_lua_value(&lua, &val);
        assert_eq!(reply.result, Ok("hi".to_string()));
        assert_eq!(reply.format, LuaOutputFormat::Markdown);
    }

    #[test]
    fn from_lua_value_table_with_markdown_format_and_is_error_captures_format() {
        // The format field is read on its own, separate from is_error, so a
        // handler that fails can still ask for its error message to be rendered
        // as markdown.
        let lua = Lua::new();
        let val = reply_table(&lua, "boom", Some(LUA_FORMAT_MARKDOWN), true);
        let reply = ToolCallReply::from_lua_value(&lua, &val);
        assert_eq!(reply.result, Err("boom".to_string()));
        assert_eq!(reply.format, LuaOutputFormat::Markdown);
    }

    #[test]
    fn from_lua_value_table_without_format_defaults_to_plain() {
        let lua = Lua::new();
        let val = reply_table(&lua, "hi", None, false);
        let reply = ToolCallReply::from_lua_value(&lua, &val);
        assert_eq!(reply.result, Ok("hi".to_string()));
        assert_eq!(reply.format, LuaOutputFormat::Plain);
    }

    #[test]
    fn from_lua_value_non_table_defaults_to_plain() {
        let lua = Lua::new();
        let string_val = LuaValue::String(lua.create_string("hello").unwrap());
        let reply = ToolCallReply::from_lua_value(&lua, &string_val);
        assert_eq!(reply.result, Ok("hello".to_string()));
        assert_eq!(reply.format, LuaOutputFormat::Plain);

        let bool_reply = ToolCallReply::from_lua_value(&lua, &LuaValue::Boolean(true));
        assert_eq!(bool_reply.result, Err(TOOL_HANDLER_RETURN_ERR.to_string()));
        assert_eq!(bool_reply.format, LuaOutputFormat::Plain);
    }

    #[test]
    fn from_lua_value_extracts_diff_fields() {
        let lua = Lua::new();

        let t = lua.create_table().unwrap();
        t.set("llm_output", "edited file.rs").unwrap();
        t.set("diff_path", "/tmp/file.rs").unwrap();
        t.set("diff_before", "old content").unwrap();
        t.set("diff_after", "new content").unwrap();
        let diff = ToolCallReply::from_lua_value(&lua, &LuaValue::Table(t))
            .diff
            .expect("diff should be Some");
        assert_eq!(diff.path, "/tmp/file.rs");
        assert_eq!(diff.before, "old content");
        assert_eq!(diff.after, "new content");

        let partial = lua.create_table().unwrap();
        partial.set("llm_output", "patched").unwrap();
        partial.set("diff_path", "/tmp/file.rs").unwrap();
        let d = ToolCallReply::from_lua_value(&lua, &LuaValue::Table(partial))
            .diff
            .unwrap();
        assert_eq!(d.before, "");
        assert_eq!(d.after, "");
    }

    #[test]
    fn start_annotation_returns_none_for_non_array_or_missing() {
        let no_field = invocation(serde_json::json!({"edits": [1, 2]}));
        assert_eq!(no_field.start_annotation(), None);

        let not_array = LuaToolInvocation {
            start_annotation: Some(StartAnnotation::Count(Arc::from("edit"))),
            ..invocation(serde_json::json!({"edit": "not an array"}))
        };
        assert_eq!(not_array.start_annotation(), None);

        let wrong_key = LuaToolInvocation {
            start_annotation: Some(StartAnnotation::Count(Arc::from("edit"))),
            ..invocation(serde_json::json!({"other_field": [1, 2]}))
        };
        assert_eq!(wrong_key.start_annotation(), None);
    }

    #[test_case::test_case("edits", serde_json::json!({"edits": [1]}),      Some("1 edit")   ; "singular")]
    #[test_case::test_case("edits", serde_json::json!({"edits": [1, 2, 3]}), Some("3 edits")  ; "plural")]
    #[test_case::test_case("item",  serde_json::json!({"item": [1, 2]}),     Some("2 items")  ; "field_without_trailing_s")]
    #[test_case::test_case("edits", serde_json::json!({"edits": []}),        Some("0 edits")  ; "empty_array")]
    fn start_annotation_count(field: &str, input: Value, expected: Option<&str>) {
        let inv = LuaToolInvocation {
            start_annotation: Some(StartAnnotation::Count(Arc::from(field))),
            ..invocation(input)
        };
        assert_eq!(inv.start_annotation(), expected.map(String::from));
    }

    #[tokio::test]
    async fn start_without_tool_use_id_is_noop() {
        let inv = LuaToolInvocation {
            has_start_fn: true,
            ..invocation(serde_json::json!({"code": "x"}))
        };
        let ctx = maki_agent::tools::test_support::stub_ctx(&maki_agent::AgentMode::Build);
        inv.start(&ctx).await;
    }

    /// Once the timeout ended the model call, a move landing late finds
    /// nothing to move, so the two never both answer it.
    #[test_case::test_case(true ; "own_call")]
    #[test_case::test_case(false ; "nested_call")]
    #[tokio::test]
    async fn the_backstop_fires_for_a_call_still_in_the_foreground(own_call: bool) {
        let (call, _run, _task) = call_scope(false);
        wake_or_fail(backstop(Duration::ZERO, Some(&*call), own_call)).await;
        assert_eq!(call.cancel().is_cancelled(), own_call);
        assert_eq!(call.move_to(moved_home()).is_err(), own_call);
    }

    /// A bash nested in a moved batch would otherwise die at its own timeout.
    #[test_case::test_case(true ; "own_call")]
    #[test_case::test_case(false ; "nested_call")]
    #[tokio::test]
    async fn the_backstop_never_fires_once_the_call_moved(own_call: bool) {
        let (call, _run, _task) = call_scope(true);
        let fired = wake_or_fail(async {
            tokio::select! {
                biased;
                () = backstop(Duration::ZERO, Some(&*call), own_call) => true,
                () = yield_now() => false,
            }
        })
        .await;
        assert!(!fired);
    }
}
