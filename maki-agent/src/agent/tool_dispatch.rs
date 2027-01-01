use std::borrow::Cow;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::{Future, pending};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::join_all;
use serde_json::{Value, json};
use tokio::time::timeout_at;
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, error, warn};

use crate::agent::CallInstructions;
use crate::call_scope::{CallGuard, CallScope};
use crate::cancel::CancelToken;
use crate::mcp::transport::ToolReply;
use crate::mcp::{
    McpSession, TOOL_SEARCH_TOOL_NAME, ToolDeferral, UNKNOWN_MCP, internal_tool_name, is_wire_name,
};
use crate::permissions::{LayerAnswer, PermissionCheck, PromptLayers};
use crate::tools::hook::{
    Authority, ChainCut, HookCall, HookStage, OUTPUT_IS_ERROR, OUTPUT_TEXT, Verdict, bounded,
};
use crate::tools::registry::{
    BoxFuture, HeaderResult, InstalledHook, RegisteredTool, Tool, ToolInvocation,
};
use crate::tools::{
    CallOrigin, DEADLINE_EXCEEDED, FileKey, LocalTool, LocalToolFn, MovedCall, MovedLand,
    PermissionScopes, ToolAudience, ToolContext, ToolExecResult, ToolLive, truncate_bytes,
};
use crate::{
    AgentError, AgentEvent, AgentSeed, CallRecord, TextOutput, ToolDoneEvent, ToolOutput,
    ToolStartEvent,
};
use maki_config::ToolKey;
use maki_storage::id::SessionRef;

const DOOM_LOOP_THRESHOLD: usize = 3;
const DOOM_LOOP_MESSAGE: &str = "You have called this tool with the same (or nearly identical) input 3 times in a row. You are stuck in a loop. Break out and try a different approach.";
const UNKNOWN_TOOL_PREFIX: &str = "unknown tool";
const INVALID_ARGUMENTS_PREFIX: &str = "invalid tool input: the arguments were not valid JSON";
/// A frame never drops a tool, so a server that went away, or stopped
/// publishing one, leaves its names listed. Saying so stops the model from
/// retrying them.
const MCP_SERVER_GONE: &str =
    "Its MCP server is not connected or no longer offers it, so it cannot be called now.";
/// A fork lists its origin's whole array for the prompt cache, so a listed
/// name can be one it may not run.
pub const NOT_CALLABLE_HERE: &str = "This session cannot call it, even if it is listed.";
const MCP_PERM_SCOPE_MAX_BYTES: usize = 200;
const MCP_SUMMARY_PREFIX: &str = "mcp: ";
const SEARCH_QUERY_FIELD: &str = "query";

const SOURCE_NATIVE: &str = "native";
const SOURCE_LOCAL: &str = "local";
const SOURCE_MCP: &str = "mcp";
const SOURCE_UNKNOWN: &str = "unknown";
const BASH_TOOL: &str = "bash";
const BASH_COMMAND_FIELD: &str = "command";
const GIT_COMMIT: &str = "git commit";
const GH_PR_CREATE: &str = "gh pr create";

const ERROR_CANCELLED: &str = "cancelled";
const ERROR_TIMEOUT: &str = "timeout";
const ERROR_DENIED: &str = "permission_denied";
const ERROR_NOT_FOUND: &str = "not_found";
const ERROR_INVALID_INPUT: &str = "invalid_input";
const ERROR_OTHER: &str = "error";

/// A telemetry counter is not worth an unbounded diff; past this,
/// `similar` returns a coarser but still valid one.
const DIFF_TIMEOUT: Duration = Duration::from_millis(100);

/// The longest window a chain gets. An input chain ends sooner when its call
/// does. Generous, because a layer may shell out before it decides, but a
/// layer that parks and never comes back has to end somewhere short of "when
/// the user gives up".
const HOOK_CHAIN_MAX: Duration = Duration::from_secs(60);

pub(super) struct RecentCalls(VecDeque<(String, u64)>);

impl RecentCalls {
    pub(super) fn new() -> Self {
        Self(VecDeque::new())
    }

    /// Sorts keys and trims strings first, so key reordering and whitespace
    /// churn around a value do not dodge the guard. Interior whitespace is
    /// kept, it can matter inside a command or pattern.
    fn hash_input(input: &Value) -> u64 {
        let mut input = input.clone();
        input.sort_all_objects();
        trim_strings(&mut input);
        let mut h = DefaultHasher::new();
        input.to_string().hash(&mut h);
        h.finish()
    }

    fn is_doom_loop(&self, name: &str, input: &Value) -> bool {
        let hash = Self::hash_input(input);
        self.0.len() >= DOOM_LOOP_THRESHOLD - 1
            && self
                .0
                .iter()
                .rev()
                .take(DOOM_LOOP_THRESHOLD - 1)
                .all(|(n, h)| n == name && *h == hash)
    }

    fn record(&mut self, name: String, input: &Value) {
        self.0.push_back((name, Self::hash_input(input)));
        if self.0.len() > DOOM_LOOP_THRESHOLD {
            self.0.pop_front();
        }
    }
}

fn trim_strings(value: &mut Value) {
    match value {
        Value::String(s) => *s = s.trim().to_owned(),
        Value::Array(items) => items.iter_mut().for_each(trim_strings),
        Value::Object(map) => map.values_mut().for_each(trim_strings),
        _ => {}
    }
}

/// Every tool call in maki lands here (native, Lua, MCP, subagents, batch
/// children), which makes it the one place telemetry has to wrap, the one
/// place [hooks] fire, and the one place a model call's [`CallInstructions`]
/// are drained onto its output.
///
/// [hooks]: crate::tools::hook
pub async fn run(
    id: String,
    name: &str,
    input: &Value,
    ctx: &ToolContext,
    origin: CallOrigin,
) -> ToolDoneEvent {
    let resolved = resolve(ctx, name);
    let name = resolved.name;
    let hook = Hook::of(ctx, &resolved, origin);

    let verdict = match &hook {
        Some(hook) => hook.filter_input(&id, input).await,
        None => Verdict::Unchanged,
    };
    let (input, ask) = match verdict {
        Verdict::Unchanged => (Cow::Borrowed(input), None),
        Verdict::Replaced(value) => {
            debug!(tool = %name, "input hook rewrote the call");
            (Cow::Owned(value), None)
        }
        Verdict::Ask {
            reason,
            input: rewritten,
        } => {
            debug!(tool = %name, reason = %reason, "input hook escalated the call to the user");
            (
                rewritten.map_or(Cow::Borrowed(input), Cow::Owned),
                Some(reason),
            )
        }
        Verdict::Denied(reason) => {
            warn!(tool = %name, reason = %reason, "input hook stopped the call");
            return ToolDoneEvent::new(id, Arc::from(name), ToolOutput::Plain(reason.into()), true);
        }
    };

    let source = maki_otel::enabled().then(|| resolved.route.source());
    let started = Instant::now();
    let Ran { mut done, moved } = run_inner(
        resolved,
        id,
        &input,
        ctx,
        origin,
        ask.as_deref(),
        hook.as_ref(),
    )
    .await;
    let took = started.elapsed();
    let output = OutputPipeline {
        hook,
        ctx,
        origin,
        tool: name,
        source,
    };
    match moved {
        None => output.apply(&mut done, &input, Filtered::Final(took)).await,
        Some(moved) => {
            let tail = output.detach(&done, &input, started);
            tail.publish(&mut done, moved).await;
        }
    }
    done.call = Some(Box::new(CallRecord {
        input: input.into_owned(),
        duration: took,
    }));
    done
}

/// What a route hands back. Only a native call can move, and then `done`
/// holds its receipt.
struct Ran {
    done: ToolDoneEvent,
    moved: Option<MovedCall>,
}

impl From<ToolDoneEvent> for Ran {
    fn from(done: ToolDoneEvent) -> Self {
        Self { done, moved: None }
    }
}

/// What dispatch makes of a tool's result, a moved call's final one included.
fn ran(id: String, tool: Arc<str>, result: ToolExecResult) -> Ran {
    let ToolExecResult {
        output,
        annotation,
        written_path,
        moved,
    } = result;
    let backgrounded = moved.is_some();
    let done = match output {
        Ok(output) => ToolDoneEvent {
            annotation,
            written_path,
            backgrounded,
            ..ToolDoneEvent::new(id, tool, output, false)
        },
        Err(message) => ToolDoneEvent {
            tool,
            backgrounded,
            ..ToolDoneEvent::error(id, message)
        },
    };
    Ran { done, moved }
}

/// Everything a call's output passes through before anyone reads it: the
/// output hook, the instructions its call found, telemetry. An unmoved call's
/// output takes it in [`run`]. A moved call's receipt takes it in
/// [`MovedPipeline::publish`], and its final result in
/// [`MovedPipeline::land`], so none of them can skip a
/// stage another has. Instructions are drained, so each block rides on the
/// first of them that reaches the model.
struct OutputPipeline<'a> {
    hook: Option<Hook<'a>>,
    ctx: &'a ToolContext,
    origin: CallOrigin,
    tool: &'a str,
    source: Option<Cow<'static, str>>,
}

#[derive(Clone, Copy)]
enum Filtered {
    /// Tells a layer the call moved and its result comes later. It can still
    /// carry the call's own output, like the last lines of a command.
    Receipt,
    /// What the call ended with, the only one telemetry reports.
    Final(Duration),
}

impl OutputPipeline<'_> {
    async fn apply(&self, done: &mut ToolDoneEvent, input: &Value, filtered: Filtered) {
        if let Some(hook) = &self.hook {
            hook.filter_output(done, input, matches!(filtered, Filtered::Receipt))
                .await;
        }
        if self.origin.is_model() {
            attach_call_instructions(self.ctx, done);
        }
        if let (Some(source), Filtered::Final(took)) = (&self.source, filtered) {
            report(done, self.tool, source, input, took);
        }
    }

    /// The call's own cancel belongs to its turn: a stop fires it before the
    /// final reply exists, which would end the output chain unheard and let
    /// the raw text through. So a moved call's outputs answer to their
    /// [window](Hook::window) alone.
    fn detach(self, receipt: &ToolDoneEvent, input: &Value, started: Instant) -> MovedPipeline {
        MovedPipeline {
            layer: self.hook.map(|hook| hook.layer),
            ctx: ToolContext {
                cancel: CancelToken::none(),
                ..self.ctx.clone()
            },
            origin: self.origin,
            source: self.source,
            id: receipt.id.clone(),
            tool: Arc::clone(&receipt.tool),
            input: input.clone(),
            started,
        }
    }
}

/// A moved call's [`OutputPipeline`], owned, so it outlives the turn that
/// dispatched the call. Only a native call moves, and its registry name is
/// the name it was called by, so `tool` serves as both.
struct MovedPipeline {
    layer: Option<HookLayer>,
    ctx: ToolContext,
    origin: CallOrigin,
    source: Option<Cow<'static, str>>,
    id: String,
    tool: Arc<str>,
    input: Value,
    started: Instant,
}

impl MovedPipeline {
    fn output(&self) -> OutputPipeline<'_> {
        OutputPipeline {
            hook: self
                .layer
                .clone()
                .map(|layer| layer.bind(&self.ctx, &self.tool)),
            ctx: &self.ctx,
            origin: self.origin,
            tool: &self.tool,
            source: self.source.clone(),
        }
    }

    /// The one place a move becomes the model's. A receipt the model reads as
    /// an error (an output layer denied it) tells it the call failed, so the
    /// move is dropped unpublished: its work is fired, its receipt forgotten,
    /// and the call ends as the model was told rather than reporting back
    /// later on a call it already retried.
    async fn publish(self, receipt: &mut ToolDoneEvent, moved: MovedCall) {
        self.output()
            .apply(receipt, &self.input, Filtered::Receipt)
            .await;
        if receipt.is_error {
            warn!(
                id = %self.id,
                tool = %self.tool,
                "the receipt reached the model as an error, so the call does not move"
            );
            receipt.backgrounded = false;
            drop(moved);
            return;
        }
        let MovedCall { result, land } = moved;
        tokio::spawn(self.land(result, Landing(Some(land))));
    }

    async fn land(self, result: BoxFuture<'static, Option<ToolExecResult>>, landing: Landing) {
        let Some(result) = result.await else {
            warn!(id = %self.id, tool = %self.tool, "moved call ended without a reply");
            landing.land(None);
            return;
        };
        let mut done = ran(self.id.clone(), Arc::clone(&self.tool), result).done;
        let took = self.started.elapsed();
        self.output()
            .apply(&mut done, &self.input, Filtered::Final(took))
            .await;
        landing.land(Some(done));
    }
}

/// A published move's `land`. The model read the receipt, so a pipeline that
/// dies before landing (a panicking layer, an executor shutting down) still
/// lands `None`, and the model hears the call was lost.
struct Landing(Option<MovedLand>);

impl Landing {
    fn land(mut self, done: Option<ToolDoneEvent>) {
        if let Some(land) = self.0.take() {
            land(done);
        }
    }
}

impl Drop for Landing {
    fn drop(&mut self) {
        if let Some(land) = self.0.take() {
            land(None);
        }
    }
}

/// A file counts as seen only once its block is on an output the model reads,
/// and the insert is what settles which of two sibling calls that found the
/// same file in one turn carries it.
fn attach_call_instructions(ctx: &ToolContext, done: &mut ToolDoneEvent) {
    let found = ctx.call_instructions.take();
    if found.is_empty() {
        return;
    }
    let Some(slot) = Arc::make_mut(&mut done.output).instructions_slot() else {
        warn!(
            count = found.len(),
            "output shape cannot carry instruction blocks, dropping them"
        );
        return;
    };
    let blocks: Vec<_> = found
        .into_iter()
        .filter(|block| {
            !ctx.loaded_instructions
                .contains_or_insert(PathBuf::from(&block.path))
        })
        .collect();
    if !blocks.is_empty() {
        *slot = Some(blocks);
    }
}

/// The hook installed on this registry, bound to one call. `None` when nobody
/// installed one, or when the name routes nowhere to run.
///
/// The call id is handed to each stage instead of held, because `run_inner`
/// owns it in between.
struct Hook<'a> {
    layer: HookLayer,
    ctx: &'a ToolContext,
    tool: &'a str,
}

/// The part of a [`Hook`] that borrows nothing, so a moved call keeps the
/// binding it was dispatched with, even after its plugin unloads.
#[derive(Clone)]
struct HookLayer {
    installed: InstalledHook,
    /// Held for `tool_kind`, which borrows from it. Copying the kind out would
    /// cost an allocation on every call, even the ones no layer reads.
    native: Option<Arc<dyn Tool>>,
    origin: CallOrigin,
    authority: Authority,
}

impl HookLayer {
    fn bind<'a>(self, ctx: &'a ToolContext, tool: &'a str) -> Hook<'a> {
        Hook {
            layer: self,
            ctx,
            tool,
        }
    }
}

impl<'a> Hook<'a> {
    fn of(ctx: &'a ToolContext, resolved: &Resolved<'a>, origin: CallOrigin) -> Option<Self> {
        let layer = HookLayer {
            installed: ctx.registry.hook()?,
            native: match &resolved.route {
                Route::Native(entry) => Some(Arc::clone(&entry.tool)),
                _ => None,
            },
            origin,
            authority: resolved.route.authority()?,
        };
        Some(layer.bind(ctx, resolved.name))
    }

    async fn filter_input(&self, tool_id: &str, input: &Value) -> Verdict {
        if !self.layer.installed.wraps(self.tool, HookStage::Input) {
            return Verdict::Unchanged;
        }
        let cancelled = Verdict::Denied(ERROR_CANCELLED.to_owned());
        self.fire(
            HookStage::Input,
            self.call(HookStage::Input, tool_id, None),
            input.clone(),
            cancelled,
        )
        .await
    }

    /// Rewrites the finished event in place. Text and error flag move together,
    /// so a hook that cannot reach the text cannot flip the flag either.
    async fn filter_output(&self, done: &mut ToolDoneEvent, input: &Value, receipt: bool) {
        if !self.layer.installed.wraps(self.tool, HookStage::Output) {
            return;
        }
        let was_error = done.is_error;
        // The output has not reached the session or the UI yet, so `make_mut`
        // takes the allocation instead of cloning it. Publishing the event any
        // earlier would still be correct, only silently back to deep copies.
        debug_assert_eq!(
            Arc::strong_count(&done.output),
            1,
            "a tool output hook ran on an already-published output: whoever \
             published it before this point turned every hook into a deep copy"
        );
        let Some(text) = Arc::make_mut(&mut done.output).filterable_text_mut() else {
            debug!(
                tool = %self.tool,
                "output hook skipped: this output renders from fields, not prose"
            );
            return;
        };
        let value = json!({ OUTPUT_TEXT: &*text, OUTPUT_IS_ERROR: was_error });
        let call = HookCall {
            receipt,
            ..self.call(HookStage::Output, &done.id, Some(input))
        };
        let verdict = self
            .fire(HookStage::Output, call, value, Verdict::Unchanged)
            .await;
        let denied = matches!(verdict, Verdict::Denied(_));
        let (rewritten, is_error) = match verdict {
            Verdict::Unchanged | Verdict::Ask { .. } => return,
            // Nothing left to stop, so the reason becomes what the model reads.
            Verdict::Denied(reason) => (reason, true),
            Verdict::Replaced(value) => match value.get(OUTPUT_TEXT).and_then(Value::as_str) {
                Some(replaced) => (
                    replaced.to_owned(),
                    value
                        .get(OUTPUT_IS_ERROR)
                        .and_then(Value::as_bool)
                        .unwrap_or(was_error),
                ),
                None => {
                    warn!(
                        tool = %self.tool,
                        field = OUTPUT_TEXT,
                        "output hook replaced the output without a text field, leaving it alone"
                    );
                    return;
                }
            },
        };
        *text = rewritten;
        done.is_error = is_error;
        if denied {
            Arc::make_mut(&mut done.output).drop_images();
        }
        debug!(tool = %self.tool, "output hook rewrote the output");
    }

    /// Cancellation outranks a hook: nobody is left to read the verdict, so
    /// the wait ends with `on_cancel`. A chain the host never answers ends like
    /// one the host dropped at its window: the value passes through unchanged.
    async fn fire(
        &self,
        stage: HookStage,
        call: HookCall<'_>,
        value: Value,
        on_cancel: Verdict,
    ) -> Verdict {
        let chain = self.layer.installed.run(stage, value, &call);
        match self.bounded(call.deadline, chain).await {
            Ok(verdict) => verdict,
            Err(ChainCut::Cancelled) => on_cancel,
            Err(ChainCut::Lapsed) => {
                warn!(
                    tool = %self.tool,
                    stage = stage.as_str(),
                    "hook chain never answered within its window, leaving the value as it was"
                );
                Verdict::Unchanged
            }
        }
    }

    async fn bounded<T>(
        &self,
        deadline: Instant,
        chain: impl Future<Output = T>,
    ) -> Result<T, ChainCut> {
        let grace = self.layer.installed.answer_grace();
        bounded(&self.ctx.cancel, deadline, grace, chain).await
    }

    fn call<'b>(
        &'b self,
        stage: HookStage,
        tool_id: &'b str,
        input: Option<&'b Value>,
    ) -> HookCall<'b> {
        HookCall {
            tool: self.tool,
            tool_id,
            tool_kind: self.layer.native.as_deref().and_then(Tool::tool_kind),
            input,
            session_id: self.ctx.session_id.as_ref().map(SessionRef::as_str),
            origin: self.layer.origin,
            output_mode: self.ctx.output_mode,
            authority: self.layer.authority,
            receipt: false,
            cancel: &self.ctx.cancel,
            deadline: self.window(stage),
        }
    }

    /// Read when a stage fires, not once per call. The input chain spends from
    /// the call's budget, as the tool after it does. The output chain gets a
    /// window of its own: the result is in hand by then, and a tool that ran
    /// past its deadline would otherwise run out the layers that redact it.
    fn window(&self, stage: HookStage) -> Instant {
        let cap = Instant::now() + HOOK_CHAIN_MAX;
        match stage {
            HookStage::Input => self.ctx.deadline.at().map_or(cap, |at| at.min(cap)),
            HookStage::Output => cap,
        }
    }
}

/// The hook, bound to the call whose permission prompt it may answer.
struct PromptAsk<'a> {
    hook: &'a Hook<'a>,
    tool_id: &'a str,
    input: &'a Value,
}

impl PromptLayers for PromptAsk<'_> {
    fn answer<'a>(&'a self, scopes: &'a [String]) -> BoxFuture<'a, Option<LayerAnswer>> {
        Box::pin(async move {
            let call = self
                .hook
                .call(HookStage::Input, self.tool_id, Some(self.input));
            let chain = self
                .hook
                .layer
                .installed
                .prompt(self.input, scopes, &call, self.hook.ctx);
            self.hook.bounded(call.deadline, chain).await.ok().flatten()
        })
    }
}

/// Where a name goes for one context. Dispatch and telemetry read this one
/// answer, so a name can never be reported as one thing and run as another.
enum Route<'a> {
    Local(&'a LocalTool),
    Native(RegisteredTool),
    ToolSearch(&'a McpSession),
    Mcp(&'a McpSession, Arc<str>),
    Unknown,
}

impl Route<'_> {
    /// Registry tools report the plugin behind them, because "native" alone
    /// tells whoever reads the metric nothing.
    fn source(&self) -> Cow<'static, str> {
        match self {
            Self::Native(entry) => entry.source.as_log_field(),
            Self::Local(_) => Cow::Borrowed(SOURCE_LOCAL),
            Self::Mcp(..) => Cow::Borrowed(SOURCE_MCP),
            Self::ToolSearch(_) => Cow::Borrowed(TOOL_SEARCH_TOOL_NAME),
            Self::Unknown => Cow::Borrowed(SOURCE_UNKNOWN),
        }
    }

    /// What hooking this call would lend. Every route answers here, so a new
    /// one cannot reach a hook without naming its price. Only a declared
    /// capability, or an explicit declaration that the tool reaches nothing,
    /// narrows it: reading undeclared as free is what would let an
    /// unprivileged plugin steer `batch` or `code_execution` into any tool it
    /// likes.
    fn authority(&self) -> Option<Authority> {
        match self {
            Self::Native(entry) => Some(Authority::from(entry.tool.reach())),
            Self::ToolSearch(_) | Self::Local(_) | Self::Mcp(..) => Some(Authority::Unbounded),
            // A rewrite cannot make the name exist, so firing here would hand
            // out a tool's authority without the tool.
            Self::Unknown => None,
        }
    }
}

/// A canonical name paired with where it goes. Only [`resolve`] builds one, so
/// no caller can act on a name it forgot to canonicalize.
struct Resolved<'a> {
    name: &'a str,
    route: Route<'a>,
}

/// The tool the host has under `name` for this context. One that stands in for
/// a plugin's runs on the route of that tool, see [`stand_in`].
fn local_tool_of<'a>(ctx: &'a ToolContext, name: &str) -> Option<&'a LocalTool> {
    let local = ctx.local_tools.get(name)?;
    (local.stands_in_for.is_none() || !ctx.registry.has(name)).then_some(local)
}

/// What the host runs in place of `entry`. A tool that some other plugin
/// registered under the name runs itself.
fn stand_in<'a>(ctx: &'a ToolContext, entry: &RegisteredTool) -> Option<&'a LocalToolFn> {
    let local = ctx.local_tools.get(entry.name())?;
    (local.stands_in_for? == &*entry.source.plugin).then_some(&local.handler)
}

/// Precedence, highest first: client (ACP) tools, the registry, then MCP.
/// The context is the only input, because resolving against one session and
/// executing against another is how a tool escapes its audience.
///
/// A registry name the request's filter left out goes nowhere, and does not
/// fall through to MCP either: a model told to call `bash` by a prompt that
/// never published it must get nothing back.
fn resolve<'a>(ctx: &'a ToolContext, name: &'a str) -> Resolved<'a> {
    // Names coming back from model JSON (batch children, `call_tool`, the
    // interpreter bridge) never passed through streaming.rs, so clean up here.
    let name = super::streaming::canonical_tool_name(name);
    let route = if let Some(local) = local_tool_of(ctx, name) {
        Route::Local(local)
    } else if let Some(entry) = ctx.registry.get(name) {
        if ctx.tool_filter.matches(name) {
            Route::Native(entry)
        } else {
            Route::Unknown
        }
    } else if let Some(mcp) = ctx.mcp.as_ref() {
        match mcp.resolve(name) {
            Some(qualified) => Route::Mcp(mcp, qualified),
            None if name == TOOL_SEARCH_TOOL_NAME => Route::ToolSearch(mcp),
            None => Route::Unknown,
        }
    } else {
        Route::Unknown
    };
    Resolved { name, route }
}

/// One callable name, as [`resolve`] would route it.
pub struct Callable {
    /// The name to dispatch. Always what `resolve` was asked, never an alias.
    pub name: String,
    /// A name a host that binds tools as identifiers can use, set only when
    /// `name` is not one already (MCP servers publish `srv__get-docs`). Call
    /// `name`, bind `alias`.
    pub alias: Option<String>,
    pub source: &'static str,
    /// The audience of whatever will run, not of whatever shares its name.
    pub audience: ToolAudience,
    /// Registry tools only. MCP and host tools publish their schema to the
    /// model in the request's tool array, so repeating it here would buy an
    /// allocation per call and nothing else.
    pub schema: Option<Value>,
}

/// Every name this context can dispatch, deduplicated in [`resolve`]'s
/// precedence, so an entry always describes the tool that a call to that name
/// would actually reach. It lives beside `resolve` so the two cannot drift into
/// answering differently.
///
/// Filtered by the same filter that built the request's tool array, so a name
/// the model never saw is not one a script can reach either. What is left is
/// the caller's own policy, read off `audience` (a sandbox wants
/// `INTERPRETER`).
///
/// Recompute per call: MCP republishes its index whenever a server comes or goes.
pub fn callable(ctx: &ToolContext) -> Vec<Callable> {
    let filter = &ctx.tool_filter;
    let mut out: Vec<Callable> = Vec::new();
    let mut claimed: HashSet<String> = HashSet::new();
    // A name belongs to the first source dispatch would reach, claimed before
    // any filter runs: a registry tool this audience may not call still owns its
    // name, or MCP would publish a way around it.
    let mut claim = |name: &str, audience: ToolAudience| {
        let first = claimed.insert(name.to_owned());
        first && audience.contains(ctx.audience)
    };
    let entry_of = |name: &str, source, audience, schema| Callable {
        name: name.to_owned(),
        alias: None,
        source,
        audience,
        schema,
    };

    let mut local: Vec<(&String, &LocalTool)> = ctx.local_tools.iter().collect();
    local.sort_by(|a, b| a.0.cmp(b.0));
    for (name, tool) in local {
        if local_tool_of(ctx, name).is_some() && claim(name, tool.audience) {
            out.push(entry_of(name, SOURCE_LOCAL, tool.audience, None));
        }
    }
    for entry in ctx.registry.iter().iter() {
        let audience = entry.tool.audience();
        if !claim(entry.name(), audience) || !filter.matches(entry.name()) {
            continue;
        }
        out.push(entry_of(
            entry.name(),
            SOURCE_NATIVE,
            audience,
            Some(entry.tool.schema()),
        ));
    }
    if let Some(mcp) = ctx.mcp.as_ref() {
        let mut names = mcp.wire_names();
        names.push(TOOL_SEARCH_TOOL_NAME.to_owned());
        names.sort();
        for name in names {
            // MCP has no audience system: a server is reachable or it is not,
            // and a session holding one already offers its tools to the model.
            if claim(&name, ToolAudience::all()) {
                out.push(entry_of(&name, SOURCE_MCP, ToolAudience::all(), None));
            }
        }
    }
    assign_aliases(&mut out);
    out
}

/// Fills in `alias` for names an identifier cannot hold. A collision (a server
/// publishing both `get-docs` and `get_docs`) leaves both aliases unset rather
/// than pointing one name at the other's tool.
fn assign_aliases(tools: &mut [Callable]) {
    let aliases: Vec<Option<String>> = tools.iter().map(|t| identifier_alias(&t.name)).collect();
    let mut claims: HashMap<String, usize> = HashMap::new();
    for claimant in tools
        .iter()
        .map(|t| t.name.clone())
        .chain(aliases.iter().flatten().cloned())
    {
        *claims.entry(claimant).or_default() += 1;
    }
    // An alias always claims itself once, and never its own name, or
    // `identifier_alias` would have declined it. A second claim is therefore
    // another tool's name or alias, and then neither of them may have it.
    for (tool, alias) in tools.iter_mut().zip(aliases) {
        if alias.as_deref().is_some_and(|a| claims[a] == 1) {
            tool.alias = alias;
        }
    }
}

fn identifier_alias(name: &str) -> Option<String> {
    let is_body = |c: char| c.is_ascii_alphanumeric() || c == '_';
    // A leading digit is not something substitution can fix without inventing a
    // character the model never saw.
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    name.chars().any(|c| !is_body(c)).then(|| {
        name.chars()
            .map(|c| if is_body(c) { c } else { '_' })
            .collect()
    })
}

/// Pure router: every arm owns its own start event, permission gate and
/// telemetry, so adding a source never means editing another one's path.
///
/// `ask` is an input layer's reason to show the call to the user. Native and
/// MCP tools raise it at their own gate, so the prompt names the scopes their
/// rules would have judged. Local tools and tool search have no gate, so they
/// get one here.
async fn run_inner(
    resolved: Resolved<'_>,
    id: String,
    input: &Value,
    ctx: &ToolContext,
    origin: CallOrigin,
    ask: Option<&str>,
    hook: Option<&Hook<'_>>,
) -> Ran {
    let name = resolved.name;
    if let (Some(_), Route::Local(_) | Route::ToolSearch(_)) = (ask, &resolved.route)
        && let Err(e) = gate_on_input(ctx, &ToolKey::native(name), &id, input, ask, None).await
    {
        return ToolDoneEvent {
            tool: Arc::from(name),
            ..ToolDoneEvent::error(id, e)
        }
        .into();
    }
    match resolved.route {
        Route::Local(local) => run_local_tool(&local.handler, id, name, input, ctx, origin)
            .await
            .into(),
        Route::Native(entry) => {
            run_native_tool(entry, id, name, input, ctx, origin, ask, hook).await
        }
        Route::ToolSearch(mcp) => run_tool_search(mcp, id, input, ctx, origin).into(),
        Route::Mcp(mcp, qualified) => {
            execute_mcp_tool(ctx, mcp, &id, qualified, input, origin, ask, hook)
                .await
                .into()
        }
        Route::Unknown => {
            warn!(tool = %name, "unknown tool");
            let why = if ctx.mcp.is_some() && is_wire_name(name) {
                MCP_SERVER_GONE
            } else {
                NOT_CALLABLE_HERE
            };
            let text = format!("{UNKNOWN_TOOL_PREFIX}: {name}. {why}");
            ToolDoneEvent::new(
                id,
                Arc::from(UNKNOWN_MCP),
                ToolOutput::Plain(text.into()),
                true,
            )
            .into()
        }
    }
}

/// Parse errors skip the start event so the UI never shows a phantom spinner.
#[allow(clippy::too_many_arguments)]
async fn run_native_tool(
    entry: RegisteredTool,
    id: String,
    name: &str,
    input: &Value,
    ctx: &ToolContext,
    origin: CallOrigin,
    ask: Option<&str>,
    hook: Option<&Hook<'_>>,
) -> Ran {
    let tool_id: Arc<str> = Arc::from(entry.tool.name());
    let started = Instant::now();

    let done_error = |msg: String| -> Ran {
        ToolDoneEvent {
            tool: Arc::clone(&tool_id),
            ..ToolDoneEvent::error(id.clone(), msg)
        }
        .into()
    };

    let invocation = match entry.tool.parse(input) {
        Ok(inv) => inv,
        Err(e) => {
            warn!(
                tool = %name,
                source = %entry.source.as_log_field(),
                input_preview = %crate::tools::schema::preview(&input.to_string()),
                error = %e,
                "tool input parse failed"
            );
            return done_error(e.to_string());
        }
    };

    // The one declaration a file-mutating tool makes, and the only place its
    // four consequences live: plan-mode block, boundary block, write
    // serialization, and the stale-read check. Keyed once so all four agree on
    // what "the same file" means.
    let mutated = invocation.mutable_path().map(FileKey::new);

    if let Some(key) = &mutated
        && let Some(reason) = mutation_block(ctx, name, key)
    {
        return done_error(reason);
    }

    if origin.is_model() {
        let (summary, render_header, compact_header) = invocation.start_header().await.into_parts();
        let start = ToolStartEvent {
            id: id.clone(),
            tool: Arc::clone(&tool_id),
            summary,
            render_header,
            annotation: invocation.start_annotation(),
            input: None,
            raw_input: Some(input.clone()),
            compact_header,
        };
        let _ = ctx.event_tx.send(AgentEvent::ToolStart(Box::new(start)));
    }

    invocation.start(ctx).await;

    if let Err(e) = enforce_permission(invocation.as_ref(), name, input, ctx, &id, ask, hook).await
    {
        return done_error(e);
    }

    // Taken after the permission gate, so a pending approval prompt never
    // holds a file lock, and around the whole handler, so it may `await`
    // freely without a sibling call on the same file interleaving its
    // read-modify-write. Every early return below drops it.
    //
    // The stale-read check belongs inside the lock: outside it, two siblings
    // both pass before either writes.
    let _guard = match &mutated {
        Some(key) => {
            let guard = ctx.file_access.acquire(key).await;
            if ctx.config.stale_read_check
                && let Err(message) = ctx.file_access.check_before_edit(key)
            {
                return done_error(message);
            }
            Some(guard)
        }
        None => None,
    };

    if let Err(e) = refuse_cancelled(ctx) {
        return done_error(e);
    }
    let result = match stand_in(ctx, &entry) {
        Some(host) => {
            let input = invocation.input().unwrap_or(input).clone();
            run_stand_in(host, &id, input, ctx).await
        }
        None => invocation.execute(ctx).await,
    };

    // Nothing else could have touched the file while the guard was held, so the
    // mtime is refreshed here instead of by each write plugin remembering to.
    // Only on success: a failed or half-finished write must leave the changed
    // mtime visible, so the next edit is correctly told the file moved. A
    // receipt is half-finished: the moved work may still write.
    if result.output.is_ok()
        && result.moved.is_none()
        && let Some(key) = &mutated
    {
        ctx.file_access.record_read(key);
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    match &result.output {
        Ok(_) => debug!(
            tool = %name,
            source = %entry.source.as_log_field(),
            elapsed_ms,
            backgrounded = result.moved.is_some(),
            "tool ok"
        ),
        Err(message) => warn!(
            tool = %name,
            source = %entry.source.as_log_field(),
            elapsed_ms,
            error = %message,
            "tool failed"
        ),
    }
    ran(id, tool_id, result)
}

/// Ends at the call's deadline, as the tool it stands in for does.
async fn run_stand_in(
    host: &LocalToolFn,
    id: &str,
    input: Value,
    ctx: &ToolContext,
) -> ToolExecResult {
    let call = ToolContext {
        tool_use_id: Some(id.to_owned()),
        ..ctx.clone()
    };
    let answer = host(input, call);
    let answer = match ctx.deadline.at() {
        Some(at) => timeout_at(at.into(), answer)
            .await
            .unwrap_or_else(|_| Err(DEADLINE_EXCEEDED.to_owned())),
        None => answer.await,
    };
    answer.map(ToolOutput::Plain).into()
}

/// Header summary and body format of a call the registry cannot describe
/// (`tool_search`, MCP). Dispatch draws the standalone call from it and
/// `maki.api.get_tool` hands it to Lua, so a batch child looks the same.
#[derive(Debug)]
pub struct RoutedView {
    pub summary: String,
    pub markdown: bool,
}

impl RoutedView {
    fn tool_search(input: &Value) -> Self {
        Self {
            summary: search_query(input).to_owned(),
            markdown: true,
        }
    }

    fn mcp(qualified: &str) -> Self {
        Self {
            summary: format!("{MCP_SUMMARY_PREFIX}{qualified}"),
            markdown: false,
        }
    }

    fn output(&self, text: TextOutput) -> ToolOutput {
        if self.markdown {
            ToolOutput::Markdown(text)
        } else {
            ToolOutput::Plain(text)
        }
    }
}

fn search_query(input: &Value) -> &str {
    input[SEARCH_QUERY_FIELD].as_str().unwrap_or_default()
}

pub fn routed_view(name: &str, input: &Value) -> Option<RoutedView> {
    if name == TOOL_SEARCH_TOOL_NAME {
        Some(RoutedView::tool_search(input))
    } else if is_wire_name(name) {
        Some(RoutedView::mcp(&internal_tool_name(name)))
    } else {
        None
    }
}

/// MCP, local, and search tools never go through invocation parsing,
/// so there is no parsed input to show; the UI gets the raw JSON instead.
fn emit_raw_start(
    ctx: &ToolContext,
    origin: CallOrigin,
    id: &str,
    tool: &Arc<str>,
    header: HeaderResult,
    input: &Value,
) {
    if !origin.is_model() {
        return;
    }
    let (summary, render_header, compact_header) = header.into_parts();
    let start = ToolStartEvent {
        id: id.to_owned(),
        tool: Arc::clone(tool),
        summary,
        render_header,
        annotation: None,
        input: None,
        raw_input: Some(input.clone()),
        compact_header,
    };
    let _ = ctx.event_tx.send(AgentEvent::ToolStart(Box::new(start)));
}

/// Runs without a permission gate: search only reveals names the deferred
/// catalog already showed the model, and which servers are not running.
fn run_tool_search(
    mcp: &McpSession,
    id: String,
    input: &Value,
    ctx: &ToolContext,
    origin: CallOrigin,
) -> ToolDoneEvent {
    let tool_id: Arc<str> = Arc::from(TOOL_SEARCH_TOOL_NAME);
    let view = RoutedView::tool_search(input);
    let header = HeaderResult::plain(view.summary.clone());
    emit_raw_start(ctx, origin, &id, &tool_id, header, input);
    let deferral = ToolDeferral::for_model(&ctx.model);
    let (output, is_error) = match mcp.search_tools(search_query(input), origin, deferral) {
        Ok(found) => (found, false),
        Err(e) => (e.into(), true),
    };
    ToolDoneEvent::new(id, tool_id, view.output(output), is_error)
}

/// Why a file-mutating tool is stopped before its permission check, if it is.
fn mutation_block(ctx: &ToolContext, name: &str, key: &FileKey) -> Option<String> {
    if let Some(chat) = ctx.background_for.chat()
        && let Some(reason) = AgentSeed::background_write_block(chat)
    {
        warn!(
            tool = %name,
            %chat,
            target = %key.as_path().display(),
            reason = %reason,
            "blocked background write"
        );
        return Some(reason);
    }
    let plan = ctx.mode.plan_path();
    if plan.is_some_and(|plan| FileKey::new(plan) == *key) {
        return None;
    }
    if plan.is_some() {
        warn!(
            tool = %name,
            target = %key.as_path().display(),
            "blocked write in plan mode"
        );
        return Some(crate::tools::PLAN_WRITE_RESTRICTED.into());
    }
    ctx.permissions.boundary_block_reason(key.as_path())
}

/// May `tool` change `path` right now without asking anyone? This is for a
/// plugin that changes the disk itself, so there is no tool call to prompt
/// on, and no call to hand an input hook that could rewrite, deny or
/// escalate it. A rule or YOLO must already allow it.
pub fn silent_mutation_check(ctx: &ToolContext, tool: &str, path: &str) -> Result<(), String> {
    if let Some(reason) = mutation_block(ctx, tool, &FileKey::new(Path::new(path))) {
        return Err(reason);
    }
    if ctx
        .registry
        .hook()
        .is_some_and(|hook| hook.wraps(tool, HookStage::Input))
    {
        return Err(format!(
            "a plugin hooks `{tool}`, so it must run as a tool call"
        ));
    }
    match ctx
        .permissions
        .check(&ToolKey::native(tool), path, ctx.mode.plan_path())
    {
        PermissionCheck::Allowed => Ok(()),
        PermissionCheck::Denied(reason) => Err(reason),
        PermissionCheck::NeedsPrompt { .. } => Err(format!("`{tool}` on {path} needs permission")),
    }
}

async fn run_local_tool(
    local: &LocalToolFn,
    id: String,
    name: &str,
    input: &Value,
    ctx: &ToolContext,
    origin: CallOrigin,
) -> ToolDoneEvent {
    let tool_id: Arc<str> = Arc::from(name);
    // One that stands in for a plugin's tool reads as that one does.
    let shadowed = ctx.registry.start_header(name, input);
    let header = match shadowed.filter(|_| origin.is_model()) {
        Some(header) => header.await,
        None => HeaderResult::plain(name.to_owned()),
    };
    emit_raw_start(ctx, origin, &id, &tool_id, header, input);
    let tool_ctx = ToolContext {
        tool_use_id: Some(id.clone()),
        ..ctx.clone()
    };
    let ended = match refuse_cancelled(ctx) {
        Ok(()) => local(input.clone(), tool_ctx).await,
        Err(e) => Err(e),
    };
    let (output, is_error) = match ended {
        Ok(output) => (output, false),
        Err(e) => {
            warn!(tool = %name, error = %e, "local tool failed");
            (e.into(), true)
        }
    };
    ToolDoneEvent::new(id, tool_id, ToolOutput::Plain(output), is_error)
}

/// Enforce permission for a native tool. MCP tools bypass this — they go
/// through `execute_mcp_tool` which handles permission checking internally.
///
/// Returns an error if `name` contains dots (not a valid native tool name).
async fn enforce_permission(
    inv: &dyn ToolInvocation,
    name: &str,
    input: &Value,
    ctx: &ToolContext,
    id: &str,
    ask: Option<&str>,
    hook: Option<&Hook<'_>>,
) -> Result<(), String> {
    if name.contains('.') {
        return Err(format!(
            "enforce_permission called with dotted name: {name}"
        ));
    }
    match (inv.permission_scopes().await, ask) {
        (Some(scopes), ask) => {
            gate(ctx, &ToolKey::native(name), &scopes, id, input, ask, hook).await
        }
        (None, Some(_)) => gate_on_input(ctx, &ToolKey::native(name), id, input, ask, hook).await,
        (None, None) => Ok(()),
    }
}

/// Work that ends as the cancel comes counts, see [`CancelToken::race`]. So a
/// reply can still bring calls and the user an allow, and neither may start
/// anything.
fn refuse_cancelled(ctx: &ToolContext) -> Result<(), String> {
    if ctx.cancel.is_cancelled() {
        return Err(ERROR_CANCELLED.to_owned());
    }
    Ok(())
}

/// Every permission check passes through here, so this is where the clock
/// stops while the user decides. Someone who answers a minute later should
/// not find the call already timed out before it even started.
async fn gate(
    ctx: &ToolContext,
    tool: &ToolKey,
    scopes: &PermissionScopes,
    id: &str,
    input: &Value,
    ask: Option<&str>,
    hook: Option<&Hook<'_>>,
) -> Result<(), String> {
    let layers = hook.map(|hook| PromptAsk {
        hook,
        tool_id: id,
        input,
    });
    // The prompt channel belongs to the turn. A moved call has left it, so
    // nobody there answers for it, and a wait would hold the channel from
    // every later ask. A move during the wait withdraws the ask.
    let unmoved = ctx.call.as_deref().filter(|call| call.home().is_none());
    let moved = ctx.call.is_some() && unmoved.is_none();
    let user_response_rx = ctx.user_response_rx.as_deref().filter(|_| !moved);
    let (withdraw, ask_cancel) = ctx.cancel.child();
    let decision = ctx.permissions.enforce(
        tool,
        scopes,
        ctx.session_id.as_ref(),
        &ctx.event_tx,
        user_response_rx,
        id,
        &ask_cancel,
        ctx.mode.plan_path(),
        ask,
        layers.as_ref().map(|layers| layers as &dyn PromptLayers),
    );
    let withdrawn = async move {
        if let Some(call) = unmoved {
            call.moved().await;
            withdraw.cancel();
        }
        pending().await
    };
    let allowed_by = ctx
        .deadline
        .paused_while(async {
            tokio::select! {
                decision = decision => decision,
                never = withdrawn => never,
            }
        })
        .await
        .map_err(|e| e.to_string())?;
    if let Some(plugin) = allowed_by {
        mark_allowed_by(ctx, plugin);
    }
    Ok(())
}

/// The user never saw a prompt for this call, so its row says who let it
/// through. A call inside `batch` or `code_execution` has no row of its own,
/// so the mark goes up its caller's live stream, and `maki.agent.call_tool`
/// puts it on the closest row that can show it.
pub fn mark_allowed_by(ctx: &ToolContext, plugin: Arc<str>) {
    if let Some(id) = &ctx.tool_use_id {
        let _ = ctx.event_tx.send(AgentEvent::AllowedByPlugin {
            id: id.clone(),
            plugin: plugin.to_string(),
        });
    } else if let Some(sink) = &ctx.live_sink {
        let _ = sink.send(ToolLive::AllowedBy(plugin));
    }
}

/// For a call with no scopes of its own, like an MCP call or an escalated tool
/// without a gate. The input becomes the scope, so the prompt has something
/// to show.
async fn gate_on_input(
    ctx: &ToolContext,
    tool: &ToolKey,
    id: &str,
    input: &Value,
    ask: Option<&str>,
    hook: Option<&Hook<'_>>,
) -> Result<(), String> {
    let scope = truncate_bytes(&input.to_string(), MCP_PERM_SCOPE_MAX_BYTES);
    gate(
        ctx,
        tool,
        &PermissionScopes::single(scope),
        id,
        input,
        ask,
        hook,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn execute_mcp_tool(
    ctx: &ToolContext,
    mcp: &McpSession,
    id: &str,
    tool: Arc<str>,
    input: &Value,
    origin: CallOrigin,
    ask: Option<&str>,
    hook: Option<&Hook<'_>>,
) -> ToolDoneEvent {
    let view = RoutedView::mcp(&tool);
    let header = HeaderResult::plain(view.summary.clone());
    emit_raw_start(ctx, origin, id, &tool, header, input);
    let done = |output: TextOutput, is_error: bool| {
        ToolDoneEvent::new(
            id.to_owned(),
            Arc::clone(&tool),
            view.output(output),
            is_error,
        )
    };

    let perm_tool = match ToolKey::parse(&tool) {
        Ok(k) => k,
        Err(e) => {
            return done(format!("invalid MCP tool key '{tool}': {e}").into(), true);
        }
    };
    let allowed = gate_on_input(ctx, &perm_tool, id, input, ask, hook).await;
    if let Err(e) = allowed.and_then(|()| refuse_cancelled(ctx)) {
        return done(e.into(), true);
    }

    // Only a permitted call loads the tool.
    let loaded_tools = mcp.load_called(&tool, origin, ToolDeferral::for_model(&ctx.model));
    // A call dropped here is cancelled on its server too, and the connection
    // lives on.
    let called = ctx.cancel.race(mcp.call_tool(&tool, input)).await;
    let (reply, is_error) = match called.and_then(|reply| reply.map_err(|e| e.to_string())) {
        Ok(reply) => (reply, false),
        Err(text) => (
            ToolReply {
                text,
                images: Vec::new(),
            },
            true,
        ),
    };
    done(
        TextOutput {
            loaded_tools,
            images: reply.images,
            ..reply.text.into()
        },
        is_error,
    )
}

/// Deduplicates doom-loop repeats, then runs remaining calls in parallel.
/// `true` when one of them moved to the background.
pub(super) async fn process_tool_calls(
    response: maki_providers::StreamResponse,
    recent_calls: &mut RecentCalls,
    history: &mut super::history::History,
    ctx: &ToolContext,
) -> Result<bool, AgentError> {
    let tool_uses: Vec<(String, String, Value, Option<String>)> = response
        .message
        .tool_uses_with_input_errors()
        .map(|(id, name, input, input_error)| {
            (
                id.to_owned(),
                name.to_owned(),
                input.clone(),
                input_error.map(ToOwned::to_owned),
            )
        })
        .collect();

    history.push(response.message);

    let mut immediate_errors: Vec<ToolDoneEvent> = Vec::new();
    let mut runnable: Vec<(String, String, Value)> = Vec::new();

    for (id, name, input, input_error) in tool_uses {
        if recent_calls.is_doom_loop(&name, &input) {
            warn!(tool = %name, "doom loop detected, skipping execution");
            immediate_errors.push(ToolDoneEvent::error(id.clone(), DOOM_LOOP_MESSAGE));
        } else if let Some(error) = input_error {
            warn!(tool = %name, error = %error, "tool call arguments were not valid JSON");
            let text = format!(
                "{INVALID_ARGUMENTS_PREFIX} ({error}). Send the call again with complete JSON arguments."
            );
            immediate_errors.push(ToolDoneEvent::new(
                id,
                Arc::from(name.as_str()),
                ToolOutput::Plain(text.into()),
                true,
            ));
        } else {
            debug!(
                tool = %name,
                id = %id,
                input_preview = %crate::tools::schema::preview(&input.to_string()),
                "parsing tool call"
            );
            runnable.push((id, name.clone(), input.clone()));
        }
        recent_calls.record(name, &input);
    }

    for err in &immediate_errors {
        ctx.event_tx
            .try_send(AgentEvent::ToolDone(Box::new(err.clone())));
    }

    let mut ids = Vec::with_capacity(runnable.len());
    let mut calls = Vec::with_capacity(runnable.len());
    for (id, name, input) in runnable {
        let event_tx_clone = ctx.event_tx.clone();
        let scope = Arc::new(CallScope::new(id.clone(), &ctx.cancel));
        let tool_ctx = ToolContext {
            tool_use_id: Some(id.clone()),
            call_instructions: CallInstructions::default(),
            cancel: scope.cancel().clone(),
            call: Some(Arc::clone(&scope)),
            ..ctx.clone()
        };
        // Before the call starts, so a host that heard of it can stop it.
        let hold = ctx
            .mailbox
            .as_ref()
            .map(|mailbox| mailbox.hold_call(&scope));
        let guard = CallGuard::new(scope);
        ids.push(id.clone());
        // Abort on drop, so a run that ends mid-turn takes its calls with it.
        calls.push(AbortOnDropHandle::new(tokio::spawn(async move {
            let _guard = guard;
            let done = run(id, &name, &input, &tool_ctx, CallOrigin::Model).await;
            if let Some(hold) = hold
                && done.backgrounded
            {
                hold.moved();
            }
            event_tx_clone.try_send(AgentEvent::ToolDone(Box::new(done.clone())));
            done
        })));
    }

    // In the order the model issued the calls, whatever order they finished in.
    let results: Vec<ToolDoneEvent> = join_all(calls)
        .await
        .into_iter()
        .zip(ids)
        .map(|(joined, id)| {
            joined.unwrap_or_else(|e| {
                error!(error = %e, "tool task panicked");
                ToolDoneEvent::error(id, format!("internal error: tool panicked: {e}"))
            })
        })
        .collect();

    let moved = results.iter().any(|done| done.backgrounded);
    let mut all_results = results;
    all_results.extend(immediate_errors);
    let tool_msg = crate::tool_results(all_results);
    ctx.event_tx.send(AgentEvent::ToolResultsSubmitted {
        message: Box::new(tool_msg.clone()),
    })?;
    history.push(tool_msg);
    Ok(moved)
}

/// Low-cardinality buckets, because a raw error message would give the
/// collector a new attribute value on every call.
fn classify_error(text: &str) -> &'static str {
    let text = text.to_ascii_lowercase();
    if text.contains("cancel") {
        ERROR_CANCELLED
    } else if text.contains("timed out") || text.contains("timeout") {
        ERROR_TIMEOUT
    } else if text.contains("permission denied") || text.contains("not allowed") {
        ERROR_DENIED
    } else if text.contains("no such file") || text.contains("not found") {
        ERROR_NOT_FOUND
    } else if text.contains("invalid") || text.contains("expected") {
        ERROR_INVALID_INPUT
    } else {
        ERROR_OTHER
    }
}

fn changed_lines(before: &str, after: &str, timeout: Duration) -> (u64, u64) {
    let mut added = 0;
    let mut removed = 0;
    let diff = similar::TextDiff::configure()
        .timeout(timeout)
        .diff_lines(before, after);
    for change in diff.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => added += 1,
            similar::ChangeTag::Delete => removed += 1,
            similar::ChangeTag::Equal => {}
        }
    }
    (added, removed)
}

/// The same heuristic Claude Code uses: look at what the shell was asked to
/// do, not at what it printed.
fn git_activity(name: &str, input: &Value) {
    if name != BASH_TOOL {
        return;
    }
    let Some(command) = input.get(BASH_COMMAND_FIELD).and_then(Value::as_str) else {
        return;
    };
    if command.contains(GIT_COMMIT) {
        maki_otel::emit::commit_created();
    }
    if command.contains(GH_PR_CREATE) {
        maki_otel::emit::pull_request_created();
    }
}

fn report(done: &ToolDoneEvent, name: &str, source: &str, input: &Value, took: Duration) {
    let error_text = done.is_error.then(|| done.output.as_text());
    let tool_input = maki_otel::logs_tool_details().then(|| input.to_string());
    maki_otel::emit::tool_result(&maki_otel::emit::ToolResult {
        tool_name: name,
        tool_source: source,
        success: !done.is_error,
        duration: took,
        error_type: error_text.as_deref().map(classify_error),
        tool_input: tool_input.as_deref(),
    });
    if let ToolOutput::Diff { before, after, .. } = done.output.as_ref() {
        let (added, removed) = changed_lines(before, after, DIFF_TIMEOUT);
        maki_otel::emit::lines_of_code(added, removed);
    }
    if !done.is_error {
        git_activity(name, input);
    }
}

#[cfg(test)]
mod tests {
    use std::iter;
    use std::path::{Path, PathBuf};
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use futures::FutureExt;
    use maki_config::project::{self, TrustMode};
    use maki_config::{Effect, Permission, PermissionRule, PermissionsConfig, ToolKey};
    use maki_providers::test_support::isolated_home;
    use maki_providers::{
        ContentBlock, ImageMediaType, ImageSource, Message, Role, StreamResponse,
    };
    use maki_storage::id::MakiId;
    use test_case::test_case;
    use tokio::sync::Mutex as AsyncMutex;
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
    use tokio::time::sleep;

    use super::*;
    use crate::agent::history::History;
    use crate::call_scope::{MovedTrigger, TaskHome};
    use crate::cancel::CancelToken;
    use crate::live_session::{BACKGROUND_PLAN_WRITE_DENIED, SessionMailbox};
    use crate::mcp::test_support::{silent_session, stub_session};
    use crate::mcp::{ToolDeferral, tool_names};
    use crate::permissions::{
        PERMISSION_DENIED_PREFIX, PermissionAnswer, PermissionManager, TaggedAnswer,
    };
    use crate::template::Vars;
    use crate::tools::registry::{ToolRegistry, ToolSource};
    use crate::tools::schema::JsonPath;
    use crate::tools::test_support::{
        GUARDED_TOOL_NAME, GuardedMock, MOCK_HEADER, mock_tool, mock_tool_with_schema, stub_ctx,
        stub_ctx_with, stub_ctx_with_permissions, stub_seed,
    };
    use crate::tools::{
        BackgroundFor, BoxFuture, Deadline, DescriptionContext, ExecFuture, HeaderFuture,
        HeaderResult, MovedCall, ParseError, PermissionScopes, RequestTools, TOOL_NAME_FIELD, Tool,
        ToolAudience, ToolExecResult, ToolFilter, ToolHook, ToolReach, local_tool,
    };
    use crate::{AgentMode, Envelope, EventSender, InstructionBlock};

    const TEST_ID: &str = "t1";
    const PROBE_WIRE: &str = "srv__probe";
    const PROBE_QUALIFIED: &str = "srv.probe";
    const OTHER_WIRE: &str = "srv__other";
    const OTHER_QUALIFIED: &str = "srv.other";
    const SHADOWED_NAME: &str = "batch";
    const CLIENT_NAME: &str = "client_probe";
    const TEST_PLUGIN: &str = "test";
    const HOOK_TOOL_NAME: &str = "hook_probe";
    const HOOK_FIELD: &str = "command";
    const INSTRUCTED_TOOL: &str = "instructed";
    const PARENT_TOOL: &str = "parent";
    const CHILD_TEXT: &str = "child_done";
    const INSTRUCTION_PATH: &str = "/repo/sub/AGENTS.md";
    const MOVED_INSTRUCTION_PATH: &str = "/repo/moved/AGENTS.md";
    const INSTRUCTION_CONTENT: &str = "sub rules";
    const HOOK_PLAIN: &str = "ls";
    const HOOK_REWRITTEN_FROM: &str = "grep -r x .";
    const HOOK_REWRITTEN_TO: &str = "rg x";
    const HOOK_DENIED: &str = "sudo rm -rf /";
    const HOOK_DENY_REASON: &str = "not on my watch";
    const HOOK_OUTPUT_TEXT: &str = "trimmed";
    const HOOK_PERMISSION: Permission = Permission::Run;
    const HOOK_REACH: ToolReach = ToolReach::Capability {
        permission: HOOK_PERMISSION,
        prompted: true,
    };
    const HOOK_FIELD_TYPE: &str = "string";
    const HOOK_DIFF_COMMAND: &str = "apply";
    const HOOK_DIFF_PATH: &str = "/tmp/diffed.txt";
    const HOOK_DIFF_SUMMARY: &str = "1 file changed";
    const HOOK_SHOT_COMMAND: &str = "screenshot";
    const HOOK_SHOT_PIXELS: &str = "aGVsbG8=";
    const HOOK_ESCAPED_PATH: &str = "/tmp/not-the-plan.md";
    const TEST_PLUGIN_SOURCE: &str = "lua:test";
    const START_PROBE_NAME: &str = "start_probe";
    /// Allowed by the shared stub permissions; nothing is ever written here.
    const TEST_ROOT: &str = "/tmp";
    const PLAN_PATH: &str = "/tmp/plan.md";
    const INSIDE_ROOT: &str = "/tmp/maki-never-created/a";
    const OUTSIDE_ROOT: &str = "/etc/maki-never-created/a";
    const WRITE_TOOL: &str = "write";
    const HOOK_CALL_DEADLINE: Duration = Duration::from_secs(7);
    const HOOK_SLOW_COMMAND: &str = "slow";
    /// Real elapsed time inside the call, so the gap between the two stages'
    /// windows is a measurement rather than a race.
    const HOOK_SLOW_RUN: Duration = Duration::from_millis(20);
    const HOOK_TOOL_KIND: &str = "execute";
    const HOOK_ASK_REASON: &str = "a human should see this";
    const SCOPELESS_TOOL_NAME: &str = "scopeless";
    const SEARCH_QUERY_FIELD: &str = "query";
    const SEARCH_QUERY: &str = "probe";
    const PROMPT_THINK_TIME: Duration = Duration::from_millis(20);
    const HOOK_ANSWER_GRACE: Duration = Duration::from_millis(20);
    const MOVED_TOOL_NAME: &str = "moved_probe";
    const MOVED_RECEIPT: &str = "moved to the background";
    const MOVED_FINAL: &str = "the secret result";
    const MOVED_PANIC: &str = "the moved work blew up";
    const PARSE_ERROR: &str = "expected value at line 1 column 12";
    const HELD_BY_THE_SERVER: &str = "a cancelled call still waits for its MCP server";

    fn recent_calls(entries: &[(&str, Value)]) -> RecentCalls {
        let mut rc = RecentCalls::new();
        for (n, v) in entries {
            rc.record(n.to_string(), v);
        }
        rc
    }

    #[test_case("read", &[("read", "/a"), ("read", "/a")], true  ; "triggers_at_threshold")]
    #[test_case("read", &[("read", "/a")],                 false ; "below_threshold")]
    #[test_case("read", &[("read", "/a"), ("read", "/b")], false ; "different_input_breaks_chain")]
    #[test_case("grep", &[("glob", "/a"), ("glob", "/a")], false ; "different_tool_name")]
    #[test_case("bash", &[("bash", "/a"), ("bash", "/b"), ("bash", "/a")], false ; "interrupted_chain")]
    #[test_case("bash", &[("bash", "/a"), ("bash", "/a ")], true  ; "near_duplicate_whitespace_triggers")]
    fn doom_loop_detection(name: &str, history: &[(&str, &str)], expected: bool) {
        let entries: Vec<_> = history
            .iter()
            .map(|(n, p)| (*n, serde_json::json!({"path": p})))
            .collect();
        let input = serde_json::json!({"path": "/a"});
        assert_eq!(recent_calls(&entries).is_doom_loop(name, &input), expected);
    }

    #[test_case(json!({"path": "/a "}), json!({"path": "\n/a"}), true ; "trimmed_whitespace")]
    #[test_case(json!({"path": "/a", "offset": 1}), json!({"offset": 1, "path": "/a"}), true ; "reordered_keys")]
    #[test_case(json!({"command": "grep \"a  b\""}), json!({"command": "grep \"a b\""}), false ; "interior_whitespace_kept")]
    #[test_case(json!({"path": "/a", "offset": 1}), json!({"path": "/a", "offset": 201}), false ; "paginated_read")]
    fn doom_loop_input_normalization(a: Value, b: Value, same: bool) {
        assert_eq!(
            RecentCalls::hash_input(&a) == RecentCalls::hash_input(&b),
            same
        );
    }

    fn local_ctx(
        name: &str,
        f: impl Fn(&Value) -> Result<String, String> + Send + Sync + 'static,
    ) -> ToolContext {
        let mut ctx = stub_ctx(&AgentMode::Build);
        ctx.local_tools = Arc::new(HashMap::from([(
            name.to_owned(),
            local_tool(ToolAudience::all(), move |input, _ctx| {
                let result = f(&input);
                Box::pin(async move { result })
            }),
        )]));
        ctx
    }

    async fn dispatch(ctx: &ToolContext, name: &str, input: &Value) -> ToolDoneEvent {
        run(TEST_ID.into(), name, input, ctx, CallOrigin::Model).await
    }

    async fn dispatch_nested(ctx: &ToolContext, name: &str, input: &Value) -> ToolDoneEvent {
        run(TEST_ID.into(), name, input, ctx, CallOrigin::Nested).await
    }

    fn with_mcp(mut ctx: ToolContext, mcp: &McpSession) -> ToolContext {
        ctx.mcp = Some(mcp.clone());
        ctx
    }

    /// Publishes the tools with empty descriptions: search matches on the name.
    fn stub_mcp(qualified: &[&str]) -> McpSession {
        let tools: Vec<_> = qualified.iter().map(|name| (*name, "")).collect();
        stub_session(&tools)
    }

    fn mcp_ctx(mcp: &McpSession) -> ToolContext {
        with_mcp(stub_ctx(&AgentMode::Build), mcp)
    }

    fn registered(tool: Arc<dyn Tool>) -> Arc<ToolRegistry> {
        let registry = ToolRegistry::new();
        register(&registry, tool);
        Arc::new(registry)
    }

    fn register(registry: &ToolRegistry, tool: Arc<dyn Tool>) {
        registry
            .register(
                tool,
                ToolSource {
                    plugin: TEST_PLUGIN.into(),
                },
            )
            .unwrap();
    }

    fn registry_with(names: &[&str]) -> Arc<ToolRegistry> {
        let registry = ToolRegistry::new();
        for name in names {
            register(&registry, mock_tool(name, ToolAudience::all()));
        }
        Arc::new(registry)
    }

    fn ruled_ctx(mode: &AgentMode, tool: ToolKey, effect: Effect) -> ToolContext {
        rules_ctx(
            mode,
            vec![PermissionRule {
                tool,
                scope: None,
                effect,
            }],
        )
    }

    fn rules_ctx(mode: &AgentMode, rules: Vec<PermissionRule>) -> ToolContext {
        let config = PermissionsConfig {
            rules,
            ..Default::default()
        };
        let permissions = Arc::new(PermissionManager::new(
            config,
            PathBuf::from(TEST_ROOT),
            project::resolve_noninteractive(Path::new(TEST_ROOT), TrustMode::Session)
                .project_config,
            Arc::default(),
        ));
        stub_ctx_with_permissions(mode, permissions)
    }

    fn denying_ctx(tool: ToolKey) -> ToolContext {
        ruled_ctx(&AgentMode::Build, tool, Effect::Deny)
    }

    fn build_ctx() -> ToolContext {
        stub_ctx(&AgentMode::Build)
    }

    /// Its permission scope, its write target and its output are all its
    /// input, which is how a test sees the input each stage of dispatch got.
    struct HookMock(Option<ToolReach>);

    struct HookMockInvocation(String);

    impl ToolInvocation for HookMockInvocation {
        fn start_header(&self) -> HeaderFuture {
            HeaderFuture::Ready(HeaderResult::plain(HOOK_TOOL_NAME.into()))
        }
        fn permission_scopes(&self) -> BoxFuture<'_, Option<PermissionScopes>> {
            Box::pin(std::future::ready(Some(PermissionScopes::single(
                self.0.clone(),
            ))))
        }
        fn mutable_path(&self) -> Option<&Path> {
            Some(Path::new(&self.0))
        }
        fn execute<'a>(self: Box<Self>, _ctx: &'a ToolContext) -> ExecFuture<'a> {
            Box::pin(async move {
                if self.0 == HOOK_SLOW_COMMAND {
                    sleep(HOOK_SLOW_RUN).await;
                }
                Ok(output_of(&self.0)).into()
            })
        }
    }

    fn ran(command: &str) -> String {
        format!("ran {command}")
    }

    /// One command answers with a shape the UI renders from fields, the one
    /// kind of output a hook may not touch.
    fn output_of(command: &str) -> ToolOutput {
        if command == HOOK_DIFF_COMMAND {
            return ToolOutput::Diff {
                path: HOOK_DIFF_PATH.to_owned(),
                before: String::new(),
                after: String::new(),
                summary: HOOK_DIFF_SUMMARY.to_owned(),
            };
        }
        if command == HOOK_SHOT_COMMAND {
            return ToolOutput::Plain(TextOutput {
                images: vec![ImageSource::new(
                    ImageMediaType::Png,
                    HOOK_SHOT_PIXELS.into(),
                )],
                ..ran(command).into()
            });
        }
        ToolOutput::Plain(ran(command).into())
    }

    /// Shared by the mock and the assertion, so the test cannot pass against
    /// some other error.
    fn missing_command() -> ParseError {
        ParseError::missing(&JsonPath::default(), HOOK_FIELD_TYPE, &[])
    }

    impl Tool for HookMock {
        fn name(&self) -> &str {
            HOOK_TOOL_NAME
        }
        fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
            "hook mock".into()
        }
        fn schema(&self) -> Value {
            serde_json::json!({"type": "object", "properties": {"command": {"type": "string"}}})
        }
        fn reach(&self) -> Option<ToolReach> {
            self.0
        }
        fn tool_kind(&self) -> Option<&str> {
            Some(HOOK_TOOL_KIND)
        }
        fn parse(&self, input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
            match input[HOOK_FIELD].as_str() {
                Some(command) => Ok(Box::new(HookMockInvocation(command.to_owned()))),
                None => Err(missing_command()),
            }
        }
    }

    /// One firing as the hook saw it.
    #[derive(Clone, Debug)]
    struct Seen {
        stage: HookStage,
        authority: Authority,
        tool: String,
        tool_id: String,
        tool_kind: Option<String>,
        input: Option<Value>,
        session_id: Option<String>,
        origin: CallOrigin,
        value: Value,
        receipt: bool,
        cancelled: bool,
        deadline: Instant,
    }

    #[derive(Clone, Copy)]
    enum Reply {
        Answers(fn(HookStage, &Value) -> Verdict),
        /// Resolves on a later poll, the way a reply from the Lua thread does.
        Late(fn(HookStage, &Value) -> Verdict),
        /// Never resolves, so only cancellation or the window ends the wait.
        Pending,
    }

    /// Stands in for the Lua slot chain: records every firing and answers with
    /// whatever the test scripted.
    #[derive(Clone)]
    struct RecordingHook {
        seen: Arc<Mutex<Vec<Seen>>>,
        wrapped: &'static [HookStage],
        reply: Reply,
    }

    impl Default for RecordingHook {
        fn default() -> Self {
            Self {
                seen: Arc::default(),
                wrapped: &HookStage::ALL,
                reply: Reply::Answers(steer_the_call),
            }
        }
    }

    /// Rewrites, denies or defers on the way in, the way a plugin steering the
    /// model off one command onto another would.
    fn steer_the_call(stage: HookStage, value: &Value) -> Verdict {
        match stage {
            HookStage::Input => match value[HOOK_FIELD].as_str() {
                Some(HOOK_DENIED) => Verdict::Denied(HOOK_DENY_REASON.into()),
                Some(HOOK_REWRITTEN_FROM) => Verdict::Replaced(call_input(HOOK_REWRITTEN_TO)),
                _ => Verdict::Unchanged,
            },
            HookStage::Output => Verdict::Unchanged,
        }
    }

    impl RecordingHook {
        fn wrapping(wrapped: &'static [HookStage]) -> Self {
            Self {
                wrapped,
                ..Self::default()
            }
        }

        fn answering(answer: fn(HookStage, &Value) -> Verdict) -> Self {
            Self {
                reply: Reply::Answers(answer),
                ..Self::default()
            }
        }

        fn never_answering(wrapped: &'static [HookStage]) -> Self {
            Self {
                wrapped,
                reply: Reply::Pending,
                ..Self::default()
            }
        }

        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }

        fn stages(&self) -> Vec<(HookStage, Authority)> {
            self.seen().iter().map(|s| (s.stage, s.authority)).collect()
        }

        fn at(&self, stage: HookStage) -> Option<Seen> {
            self.seen().into_iter().find(|s| s.stage == stage)
        }
    }

    impl ToolHook for RecordingHook {
        fn wraps(&self, _tool: &str, stage: HookStage) -> bool {
            self.wrapped.contains(&stage)
        }

        /// Short only for a chain that never answers, which a test waits out.
        /// A late answer gets a grace it never reaches, so a slow machine
        /// cannot turn it into a lapse.
        fn answer_grace(&self) -> Duration {
            match self.reply {
                Reply::Pending => HOOK_ANSWER_GRACE,
                Reply::Answers(_) | Reply::Late(_) => HOOK_CHAIN_MAX,
            }
        }

        fn run<'a>(
            &'a self,
            stage: HookStage,
            value: Value,
            call: &'a HookCall<'a>,
        ) -> BoxFuture<'a, Verdict> {
            self.seen.lock().unwrap().push(Seen {
                stage,
                authority: call.authority,
                tool: call.tool.to_owned(),
                tool_id: call.tool_id.to_owned(),
                tool_kind: call.tool_kind.map(str::to_owned),
                input: call.input.cloned(),
                session_id: call.session_id.map(str::to_owned),
                origin: call.origin,
                value: value.clone(),
                receipt: call.receipt,
                cancelled: call.cancel.is_cancelled(),
                deadline: call.deadline,
            });
            match self.reply {
                Reply::Answers(answer) => Box::pin(std::future::ready(answer(stage, &value))),
                Reply::Late(answer) => Box::pin(async move {
                    tokio::task::yield_now().await;
                    answer(stage, &value)
                }),
                Reply::Pending => Box::pin(std::future::pending()),
            }
        }

        fn prompt<'a>(
            &'a self,
            _input: &'a Value,
            _scopes: &'a [String],
            _call: &'a HookCall<'a>,
            _ctx: &'a ToolContext,
        ) -> BoxFuture<'a, Option<LayerAnswer>> {
            Box::pin(std::future::ready(None))
        }
    }

    fn hooked_ctx(ctx: ToolContext) -> (ToolContext, RecordingHook) {
        hooked_with(ctx, None, RecordingHook::default())
    }

    fn plain_hooked_ctx(hook: RecordingHook) -> (ToolContext, RecordingHook) {
        hooked_with(build_ctx(), None, hook)
    }

    fn hooked_with(
        mut ctx: ToolContext,
        reach: Option<ToolReach>,
        hook: RecordingHook,
    ) -> (ToolContext, RecordingHook) {
        ctx.registry = registered(Arc::new(HookMock(reach)));
        ctx.registry.set_hook(hook.clone());
        (ctx, hook)
    }

    fn cancelled_token() -> CancelToken {
        let (trigger, token) = CancelToken::new();
        trigger.cancel();
        token
    }

    fn call_input(command: &str) -> Value {
        serde_json::json!({ HOOK_FIELD: command })
    }

    fn both_stages(authority: Authority) -> Vec<(HookStage, Authority)> {
        HookStage::ALL.map(|stage| (stage, authority)).into()
    }

    /// The rewritten call is the one that runs and the one the rules judge.
    /// Were it the other way round, an `allow bash: git status` rule would be a
    /// way to run anything.
    #[test_case(build_ctx                                       , false ; "reaches_execute")]
    #[test_case(|| denying_ctx(ToolKey::native(HOOK_TOOL_NAME))  , true  ; "reaches_the_permission_prompt")]
    #[tokio::test]
    async fn an_input_rewrite_is_the_call_that_runs(build: fn() -> ToolContext, is_error: bool) {
        let (ctx, _hook) = hooked_ctx(build());
        let done = dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_REWRITTEN_FROM)).await;

        let text = done.output.as_text();
        assert_eq!(done.is_error, is_error, "{text}");
        assert!(
            text.contains(HOOK_REWRITTEN_TO) && !text.contains(HOOK_REWRITTEN_FROM),
            "everything downstream names the rewritten command: {text}"
        );
    }

    #[tokio::test]
    async fn input_hook_denial_never_runs_the_tool() {
        let (ctx, hook) = hooked_ctx(stub_ctx(&AgentMode::Build));
        let done = dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_DENIED)).await;

        assert!(done.is_error);
        assert_eq!(done.output.as_text(), HOOK_DENY_REASON);
        assert_eq!(
            hook.stages(),
            vec![(HookStage::Input, Authority::Unbounded)],
            "a stopped call has no output to hook"
        );
    }

    /// Everything the model reads passes the output stage, so a hook that
    /// redacts or trims cannot be walked around by failing the call.
    #[tokio::test]
    async fn a_refused_call_still_reaches_the_output_stage() {
        let (ctx, hook) = hooked_ctx(denying_ctx(ToolKey::native(HOOK_TOOL_NAME)));
        let done = dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_PLAIN)).await;

        assert!(done.is_error);
        assert!(done.output.as_text().contains(PERMISSION_DENIED_PREFIX));
        assert_eq!(hook.stages(), both_stages(Authority::Unbounded));

        let firing = hook.at(HookStage::Output).expect("the output stage fired");
        assert_eq!(firing.value[OUTPUT_IS_ERROR], Value::Bool(true));
        let text = firing.value[OUTPUT_TEXT].as_str().unwrap_or_default();
        assert!(text.contains(PERMISSION_DENIED_PREFIX), "got: {text}");
    }

    /// A name that routes nowhere lends no authority, so nothing fires.
    #[tokio::test]
    async fn unknown_names_are_not_hooked() {
        let (ctx, hook) = hooked_ctx(stub_ctx(&AgentMode::Build));
        let done = dispatch(&ctx, "nope", &call_input(HOOK_DENIED)).await;

        assert!(done.is_error);
        assert!(done.output.as_text().contains(UNKNOWN_TOOL_PREFIX));
        assert!(hook.stages().is_empty());
    }

    fn mcp_route_ctx() -> ToolContext {
        mcp_ctx(&stub_mcp(&[PROBE_QUALIFIED]))
    }

    fn host_route_ctx() -> ToolContext {
        local_ctx(CLIENT_NAME, |_| Ok(String::new()))
    }

    /// Hooking in dispatch is what reaches a route maki did not write the code
    /// behind, and each one has to answer for what that lends. Only a declared
    /// capability, or a declaration that the tool reaches nothing, narrows the
    /// price. Everything else prices at the maximum.
    /// The name stays the one the model called, not whatever dispatch routes
    /// it to.
    #[test_case(build_ctx,      HOOK_TOOL_NAME,        Some(HOOK_REACH),       Authority::Capability(HOOK_PERMISSION) ; "a_checked_tool_lends_its_capability")]
    #[test_case(build_ctx,      HOOK_TOOL_NAME,        Some(ToolReach::Inert), Authority::Inert                       ; "an_inert_tool_lends_nothing")]
    #[test_case(build_ctx,      HOOK_TOOL_NAME,        None,                   Authority::Unbounded                   ; "a_tool_declaring_nothing_declares_no_limit")]
    #[test_case(mcp_route_ctx,  TOOL_SEARCH_TOOL_NAME, None,                   Authority::Unbounded                   ; "search_declares_nothing_either")]
    #[test_case(mcp_route_ctx,  PROBE_WIRE,            None,                   Authority::Unbounded                   ; "an_mcp_tool_is_code_maki_does_not_own")]
    #[test_case(host_route_ctx, CLIENT_NAME,           None,                   Authority::Unbounded                   ; "a_host_tool_is_code_maki_does_not_own")]
    #[test_case(stand_in_ctx,   HOOK_TOOL_NAME,        Some(ToolReach::Inert), Authority::Inert                       ; "a_stand_in_lends_what_its_tool_does")]
    #[tokio::test]
    async fn a_route_lends_the_authority_it_declares(
        build: fn() -> ToolContext,
        name: &str,
        reach: Option<ToolReach>,
        expected: Authority,
    ) {
        let (ctx, hook) = hooked_with(build(), reach, RecordingHook::default());
        dispatch(&ctx, name, &call_input(HOOK_PLAIN)).await;

        let firing = hook.at(HookStage::Input).expect("the input stage fired");
        assert_eq!(firing.authority, expected);
        assert_eq!(firing.tool, name, "hooked under the name the model called");
    }

    /// `wraps` is why an unwrapped slot costs nothing: a stage the hook
    /// declines never reaches `run` at all.
    #[test_case(&[HookStage::Input]  ; "input_only")]
    #[test_case(&[HookStage::Output] ; "output_only")]
    #[tokio::test]
    async fn a_stage_the_hook_declines_never_fires(wrapped: &'static [HookStage]) {
        let (ctx, hook) = plain_hooked_ctx(RecordingHook::wrapping(wrapped));
        let done = dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_PLAIN)).await;

        assert!(!done.is_error);
        assert_eq!(done.output.as_text(), ran(HOOK_PLAIN));
        let fired: Vec<HookStage> = hook.seen().iter().map(|s| s.stage).collect();
        assert_eq!(fired, wrapped);
    }

    /// Nobody is left reading the answer, so waiting on a verdict that never
    /// comes would only keep the call alive. Each stage keeps what it has: no
    /// input was judged, and an output already produced stands.
    #[test_case(&[HookStage::Input],  true,  ERROR_CANCELLED.to_owned() ; "input")]
    #[test_case(&[HookStage::Output], false, ran(HOOK_SLOW_COMMAND)     ; "output")]
    #[tokio::test]
    async fn a_cancelled_call_does_not_wait_for_a_verdict(
        wrapped: &'static [HookStage],
        is_error: bool,
        expected: String,
    ) {
        let mut ctx = build_ctx();
        let (trigger, cancel) = CancelToken::new();
        ctx.cancel = cancel;
        let (ctx, _hook) = hooked_with(ctx, None, RecordingHook::never_answering(wrapped));

        let input = call_input(HOOK_SLOW_COMMAND);
        let mut call = pin!(dispatch(&ctx, HOOK_TOOL_NAME, &input));
        assert!(call.as_mut().now_or_never().is_none());
        trigger.cancel();
        let done = call.await;

        assert_eq!(done.is_error, is_error);
        assert_eq!(done.output.as_text(), expected);
    }

    /// A host that never answers (one mid-reload) cannot hold the call. The
    /// chain gives up a short grace after its window and lets the value
    /// through unchanged, just like a chain the host dropped there.
    #[tokio::test]
    async fn a_chain_that_never_answers_ends_at_its_window() {
        let mut ctx = build_ctx();
        ctx.deadline = Deadline::after(Duration::ZERO);
        let never = RecordingHook::never_answering(&[HookStage::Input]);
        let (ctx, _hook) = hooked_with(ctx, None, never);

        let done = dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_PLAIN)).await;

        assert!(!done.is_error, "{}", done.output.as_text());
        assert_eq!(done.output.as_text(), ran(HOOK_PLAIN));
    }

    /// The host polls a chain before it checks the deadline, so a verdict can
    /// cross back after the call's deadline. It is still the verdict: a deny
    /// layer skipped there would let the call run, a redaction layer skipped
    /// there would hand back the raw text.
    #[test_case(HOOK_DENIED, steer_the_call,     HOOK_DENY_REASON ; "input_deny")]
    #[test_case(HOOK_PLAIN,  replace_the_output, HOOK_OUTPUT_TEXT ; "output_redaction")]
    #[tokio::test]
    async fn a_late_answer_past_the_calls_deadline_is_heard(
        command: &str,
        answer: fn(HookStage, &Value) -> Verdict,
        expected: &str,
    ) {
        let mut ctx = build_ctx();
        ctx.deadline = Deadline::after(Duration::ZERO);
        let late = RecordingHook {
            reply: Reply::Late(answer),
            ..RecordingHook::default()
        };
        let (ctx, _hook) = hooked_with(ctx, None, late);

        let done = dispatch(&ctx, HOOK_TOOL_NAME, &call_input(command)).await;

        assert!(done.is_error);
        assert_eq!(done.output.as_text(), expected);
    }

    /// A tool that overran its deadline does not take its output layers'
    /// window with it, or the layers that redact it would be skipped.
    #[tokio::test]
    async fn an_output_chain_gets_a_window_past_the_calls_deadline() {
        let mut ctx = build_ctx();
        ctx.deadline = Deadline::after(Duration::ZERO);
        let at = ctx.deadline.at();
        let (ctx, hook) = hooked_ctx(ctx);
        let before = Instant::now();

        dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_PLAIN)).await;

        let input = hook.at(HookStage::Input).expect("the input stage fired");
        let output = hook.at(HookStage::Output).expect("the output stage fired");
        assert_eq!(Some(input.deadline), at);
        assert!(output.deadline >= before + HOOK_CHAIN_MAX);
    }

    /// A chain runs off this thread, so it only dies with the call it filters
    /// when it is handed that call's own token and an instant to be killed at.
    #[tokio::test]
    async fn a_firing_carries_the_calls_cancellation_and_deadline() {
        let mut ctx = build_ctx();
        ctx.deadline = Deadline::after(HOOK_CALL_DEADLINE);
        let at = ctx.deadline.at();
        ctx.cancel = cancelled_token();
        let (ctx, hook) = hooked_ctx(ctx);

        dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_PLAIN)).await;

        let firing = hook.at(HookStage::Input).expect("the input stage fired");
        assert!(firing.cancelled, "the call's own token, not a fresh one");
        assert_eq!(
            Some(firing.deadline),
            at,
            "and no later than the call itself"
        );
    }

    /// A call with no deadline of its own still bounds each chain, or a layer
    /// that hangs hangs the call with it. Bounded from where the stage starts,
    /// too: the input chain and the tool spend from the same budget, and an
    /// output chain handed the entry-time answer would get whatever they left,
    /// which for a slow tool is nothing.
    #[tokio::test]
    async fn a_call_without_a_deadline_bounds_each_stage_from_where_it_starts() {
        let (ctx, hook) = hooked_ctx(build_ctx());
        let before = Instant::now();

        dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_SLOW_COMMAND)).await;

        let input = hook.at(HookStage::Input).expect("the input stage fired");
        let output = hook.at(HookStage::Output).expect("the output stage fired");
        assert!(
            input.deadline >= before && input.deadline <= Instant::now() + HOOK_CHAIN_MAX,
            "a deadline already past kills every chain"
        );
        assert!(
            output.deadline - input.deadline >= HOOK_SLOW_RUN,
            "the output chain inherited a window the call had already spent"
        );
    }

    fn replace_the_output(stage: HookStage, _value: &Value) -> Verdict {
        match stage {
            HookStage::Input => Verdict::Unchanged,
            HookStage::Output => Verdict::Replaced(
                serde_json::json!({OUTPUT_TEXT: HOOK_OUTPUT_TEXT, OUTPUT_IS_ERROR: true}),
            ),
        }
    }

    fn replace_the_output_without_text(stage: HookStage, _value: &Value) -> Verdict {
        match stage {
            HookStage::Input => Verdict::Unchanged,
            HookStage::Output => Verdict::Replaced(serde_json::json!({OUTPUT_IS_ERROR: true})),
        }
    }

    fn deny_the_output(stage: HookStage, _value: &Value) -> Verdict {
        match stage {
            HookStage::Input => Verdict::Unchanged,
            HookStage::Output => Verdict::Denied(HOOK_DENY_REASON.into()),
        }
    }

    /// Text and error flag move together, and a hook that has run out of call
    /// to stop has only the text left to say so with.
    #[test_case(replace_the_output,              true,  HOOK_OUTPUT_TEXT.to_owned() ; "a_replacement_moves_text_and_flag")]
    #[test_case(replace_the_output_without_text, false, ran(HOOK_PLAIN)             ; "a_replacement_without_text_changes_neither")]
    #[test_case(deny_the_output,                 true,  HOOK_DENY_REASON.to_owned() ; "a_denial_becomes_the_result")]
    #[tokio::test]
    async fn the_output_stage_decides_what_the_model_reads(
        answer: fn(HookStage, &Value) -> Verdict,
        is_error: bool,
        expected: String,
    ) {
        let (ctx, _hook) = plain_hooked_ctx(RecordingHook::answering(answer));
        let done = dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_PLAIN)).await;

        assert_eq!(done.is_error, is_error);
        assert_eq!(done.output.as_text(), expected);
    }

    #[test_case(replace_the_output, 1 ; "a_replacement_keeps_them")]
    #[test_case(deny_the_output,    0 ; "a_denial_drops_them")]
    #[tokio::test]
    async fn the_output_stage_runs_on_text_beside_images(
        answer: fn(HookStage, &Value) -> Verdict,
        images: usize,
    ) {
        let (ctx, hook) = plain_hooked_ctx(RecordingHook::answering(answer));
        let done = dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_SHOT_COMMAND)).await;

        assert!(hook.at(HookStage::Output).is_some());
        assert_eq!(done.output.images().len(), images);
    }

    /// An output the UI renders from fields carries no prose to lend, and
    /// editing it would desync the fields from the text.
    #[tokio::test]
    async fn a_rendered_output_skips_the_output_stage() {
        let (ctx, hook) = plain_hooked_ctx(RecordingHook::answering(deny_the_output));
        let done = dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_DIFF_COMMAND)).await;

        assert!(!done.is_error);
        assert_eq!(done.output.as_text(), HOOK_DIFF_SUMMARY);
        assert_eq!(
            hook.stages(),
            vec![(HookStage::Input, Authority::Unbounded)]
        );
    }

    fn instruction(path: &str) -> InstructionBlock {
        InstructionBlock {
            path: path.into(),
            content: INSTRUCTION_CONTENT.into(),
        }
    }

    fn instruction_paths(done: &ToolDoneEvent) -> Vec<String> {
        done.output
            .instructions()
            .into_iter()
            .flatten()
            .map(|block| block.path.clone())
            .collect()
    }

    /// How a [`MovedMock`]'s work ends.
    #[derive(Clone, Copy)]
    enum MovedEnding {
        Replies,
        Silent,
        Panics,
    }

    /// Finds [`INSTRUCTION_PATH`] and answers with a receipt. Its tail finds
    /// [`MOVED_INSTRUCTION_PATH`], stops the call the way a user's stop does,
    /// and ends as `ending` says. It lands where the test reads it.
    #[derive(Clone)]
    struct MovedMock {
        landed: UnboundedSender<Option<ToolDoneEvent>>,
        ending: MovedEnding,
    }

    struct MovedMockInvocation(MovedMock);

    impl ToolInvocation for MovedMockInvocation {
        fn start_header(&self) -> HeaderFuture {
            HeaderFuture::Ready(HeaderResult::plain(MOVED_TOOL_NAME.into()))
        }
        fn execute<'a>(self: Box<Self>, ctx: &'a ToolContext) -> ExecFuture<'a> {
            let MovedMock { landed, ending } = self.0;
            let (instructions, call) = (ctx.call_instructions.clone(), ctx.call.clone());
            instructions.record(vec![instruction(INSTRUCTION_PATH)]);
            let result: BoxFuture<'static, Option<ToolExecResult>> = Box::pin(async move {
                instructions.record(vec![instruction(MOVED_INSTRUCTION_PATH)]);
                call.expect("a model call has a scope").end();
                match ending {
                    MovedEnding::Replies => Some(Ok(ToolOutput::Plain(MOVED_FINAL.into())).into()),
                    MovedEnding::Silent => None,
                    MovedEnding::Panics => panic!("{MOVED_PANIC}"),
                }
            });
            Box::pin(async move {
                ToolExecResult {
                    moved: Some(MovedCall {
                        result,
                        land: Box::new(move |done| {
                            let _ = landed.send(done);
                        }),
                    }),
                    ..Ok(ToolOutput::Plain(MOVED_RECEIPT.into())).into()
                }
            })
        }
    }

    impl Tool for MovedMock {
        fn name(&self) -> &str {
            MOVED_TOOL_NAME
        }
        fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
            "moved mock".into()
        }
        fn schema(&self) -> Value {
            json!({ "type": "object" })
        }
        fn parse(&self, _input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
            Ok(Box::new(MovedMockInvocation(self.clone())))
        }
    }

    /// Dispatches a [`MovedMock`] as a model call under a hook answering
    /// with `answer`, and returns its receipt, where it lands, the call's
    /// scope and the hook.
    async fn dispatch_moved(
        ending: MovedEnding,
        answer: fn(HookStage, &Value) -> Verdict,
    ) -> (
        ToolDoneEvent,
        UnboundedReceiver<Option<ToolDoneEvent>>,
        Arc<CallScope>,
        RecordingHook,
    ) {
        let (landed, landed_rx) = unbounded_channel();
        let scope = Arc::new(CallScope::new(TEST_ID.to_owned(), &CancelToken::none()));
        let mut ctx = build_ctx();
        ctx.cancel = scope.cancel().clone();
        ctx.call = Some(Arc::clone(&scope));
        ctx.registry = registered(Arc::new(MovedMock { landed, ending }));
        let hook = RecordingHook::answering(answer);
        ctx.registry.set_hook(hook.clone());

        let receipt = dispatch(&ctx, MOVED_TOOL_NAME, &json!({})).await;
        (receipt, landed_rx, scope, hook)
    }

    fn redact_the_output(stage: HookStage, _value: &Value) -> Verdict {
        match stage {
            HookStage::Input => Verdict::Unchanged,
            HookStage::Output => Verdict::Replaced(
                serde_json::json!({OUTPUT_TEXT: HOOK_OUTPUT_TEXT, OUTPUT_IS_ERROR: false}),
            ),
        }
    }

    fn output_firings(hook: &RecordingHook) -> Vec<Seen> {
        hook.seen()
            .into_iter()
            .filter(|seen| seen.stage == HookStage::Output)
            .collect()
    }

    /// The receipt can carry the call's own output, so a redacting layer
    /// sees it as well as the final result, and can tell the two apart. A
    /// stop that came first does not cut the final's layer short, and each
    /// output carries the instructions found before it.
    #[tokio::test]
    async fn a_moved_calls_receipt_and_final_result_both_take_the_output_pipeline() {
        let (receipt, mut landed, scope, hook) =
            dispatch_moved(MovedEnding::Replies, redact_the_output).await;
        let landed = landed
            .recv()
            .await
            .expect("the tail landed")
            .expect("the call replied");

        assert!(receipt.backgrounded);
        assert!(!landed.backgrounded);
        assert!(scope.cancel().is_cancelled());
        for done in [&receipt, &landed] {
            assert!(!done.is_error);
            let text = done.output.as_text();
            assert!(text.starts_with(HOOK_OUTPUT_TEXT), "{text}");
        }
        assert_eq!(instruction_paths(&receipt), [INSTRUCTION_PATH]);
        assert_eq!(instruction_paths(&landed), [MOVED_INSTRUCTION_PATH]);
        let outputs = output_firings(&hook);
        let filtered: Vec<_> = outputs
            .iter()
            .map(|seen| (seen.value[OUTPUT_TEXT].clone(), seen.receipt))
            .collect();
        assert_eq!(
            filtered,
            [(json!(MOVED_RECEIPT), true), (json!(MOVED_FINAL), false)]
        );
        assert!(outputs.iter().all(|seen| !seen.cancelled));
    }

    /// Once the model read the receipt it is owed an end, even when the work
    /// gave no reply or the pipeline died on the way to landing it.
    #[test_case(MovedEnding::Silent ; "the_work_ends_without_a_reply")]
    #[test_case(MovedEnding::Panics ; "the_pipeline_dies")]
    #[tokio::test]
    async fn a_published_move_always_lands(ending: MovedEnding) {
        let (receipt, mut landed, _scope, hook) = dispatch_moved(ending, redact_the_output).await;

        assert!(receipt.backgrounded);
        assert!(landed.recv().await.expect("the tail landed").is_none());
        assert_eq!(hook.stages(), both_stages(Authority::Unbounded));
    }

    /// A receipt the model reads as an error tells it the call failed, so
    /// the move is never published: nothing reports back later on a call the
    /// model has likely retried.
    #[test_case(deny_the_output    ; "a_denied_receipt")]
    #[test_case(replace_the_output ; "a_receipt_rewritten_as_a_failure")]
    #[tokio::test]
    async fn a_receipt_failed_by_a_layer_unpublishes_the_move(
        answer: fn(HookStage, &Value) -> Verdict,
    ) {
        let (receipt, mut landed, _scope, hook) =
            dispatch_moved(MovedEnding::Replies, answer).await;

        assert!(receipt.is_error);
        assert!(!receipt.backgrounded);
        assert!(
            landed.recv().await.is_none(),
            "dropped unlanded, which abandons the move"
        );
        let receipts: Vec<_> = output_firings(&hook)
            .iter()
            .map(|seen| seen.receipt)
            .collect();
        assert_eq!(receipts, [true], "the final result never ran");
    }

    fn drop_the_field(stage: HookStage, _value: &Value) -> Verdict {
        match stage {
            HookStage::Input => Verdict::Replaced(serde_json::json!({})),
            HookStage::Output => Verdict::Unchanged,
        }
    }

    /// The rewrite lands before the schema check, so a shape the tool cannot
    /// parse is an ordinary parse error rather than something dispatch has to
    /// survive.
    #[tokio::test]
    async fn a_rewrite_the_tool_cannot_parse_is_a_parse_error() {
        let (ctx, _hook) = plain_hooked_ctx(RecordingHook::answering(drop_the_field));
        let done = dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_PLAIN)).await;

        assert!(done.is_error);
        assert_eq!(done.output.as_text(), missing_command().to_string());
    }

    fn rewrite_the_target(stage: HookStage, _value: &Value) -> Verdict {
        match stage {
            HookStage::Input => Verdict::Replaced(call_input(HOOK_ESCAPED_PATH)),
            HookStage::Output => Verdict::Unchanged,
        }
    }

    /// The write gate reads its target off the rewritten input, so a hook
    /// cannot point a plan-mode write anywhere but the plan file. The
    /// untouched call is the control, otherwise the gate could be refusing for
    /// some unrelated reason.
    #[test_case(RecordingHook::answering(rewrite_the_target), crate::tools::PLAN_WRITE_RESTRICTED.to_owned() ; "rewritten_away_from_the_plan_file")]
    #[test_case(RecordingHook::default(),                     ran(PLAN_PATH)                                 ; "left_on_the_plan_file")]
    #[tokio::test]
    async fn a_rewritten_write_target_is_still_plan_gated(hook: RecordingHook, expected: String) {
        let plan = AgentMode::Plan(PathBuf::from(PLAN_PATH));
        let (ctx, _hook) = hooked_with(stub_ctx(&plan), None, hook);
        let done = dispatch(&ctx, HOOK_TOOL_NAME, &call_input(PLAN_PATH)).await;

        assert_eq!(done.output.as_text(), expected);
    }

    fn planning() -> AgentMode {
        AgentMode::Plan(PathBuf::from(PLAN_PATH))
    }

    /// Background work runs in build mode, so this gate is the only place the
    /// chat's plan mode reaches it. Even the plan file gets no pass, because
    /// nobody asked a monitor to write the user's plan. A write from inside
    /// batch or code_execution must not slip past it either.
    #[test_case(planning(),       PLAN_PATH,         CallOrigin::Model,  BACKGROUND_PLAN_WRITE_DENIED.to_owned() ; "plan_file_while_the_chat_plans")]
    #[test_case(planning(),       HOOK_ESCAPED_PATH, CallOrigin::Nested, BACKGROUND_PLAN_WRITE_DENIED.to_owned() ; "nested_write_while_the_chat_plans")]
    #[test_case(AgentMode::Build, PLAN_PATH,         CallOrigin::Model,  ran(PLAN_PATH)                          ; "building_chat_follows_the_rules")]
    #[tokio::test]
    async fn background_write_follows_the_chat_mode(
        chat_mode: AgentMode,
        target: &str,
        origin: CallOrigin,
        expected: String,
    ) {
        let chat = MakiId::generate();
        let mailbox = SessionMailbox::register(chat);
        let seed = mailbox.publish_seed(stub_seed(chat));
        seed.chat.set(Default::default(), &chat_mode);
        let mut ctx = build_ctx();
        ctx.registry = registered(Arc::new(HookMock(None)));
        ctx.background_for = BackgroundFor::Chat(chat);

        let done = run(
            TEST_ID.into(),
            HOOK_TOOL_NAME,
            &call_input(target),
            &ctx,
            origin,
        )
        .await;

        assert_eq!(done.output.as_text(), expected);
    }

    /// A plugin keys its state on these, so a stage firing under another
    /// call's identity would write onto that other call.
    #[tokio::test]
    async fn both_stages_carry_the_call_id_the_session_and_the_origin() {
        let session = SessionRef::generate();
        let mut ctx = build_ctx();
        ctx.session_id = Some(session.clone());
        let (ctx, hook) = hooked_ctx(ctx);

        dispatch_nested(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_PLAIN)).await;

        let seen = hook.seen();
        assert_eq!(seen.len(), HookStage::ALL.len(), "both stages fire");
        for firing in seen {
            assert_eq!(firing.tool_id, TEST_ID);
            assert_eq!(firing.session_id.as_deref(), Some(session.as_str()));
            assert_eq!(firing.origin, CallOrigin::Nested);
        }
    }

    /// The call record is what plugins read back later, so it has to name the
    /// call that ran, and a call that never ran has none.
    #[test_case(HOOK_PLAIN,          Some(HOOK_PLAIN)        ; "an_untouched_call_records_its_input")]
    #[test_case(HOOK_REWRITTEN_FROM, Some(HOOK_REWRITTEN_TO) ; "a_rewritten_call_records_the_rewrite")]
    #[test_case(HOOK_DENIED,         None                    ; "a_stopped_call_records_nothing")]
    #[tokio::test]
    async fn the_call_record_holds_the_input_that_ran(command: &str, expected: Option<&str>) {
        let (ctx, _hook) = hooked_ctx(build_ctx());
        let done = dispatch(&ctx, HOOK_TOOL_NAME, &call_input(command)).await;

        assert_eq!(done.call.map(|c| c.input), expected.map(call_input));
    }

    /// A layer judging a result sees the call that produced it, not the one
    /// the model sent before the input stage had its say.
    #[tokio::test]
    async fn the_output_stage_sees_the_input_that_ran_and_the_tool_kind() {
        let (ctx, hook) = hooked_ctx(build_ctx());
        dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_REWRITTEN_FROM)).await;

        let input = hook.at(HookStage::Input).expect("the input stage fired");
        let output = hook.at(HookStage::Output).expect("the output stage fired");
        assert_eq!(
            input.input, None,
            "the input stage gets the input as its value"
        );
        assert_eq!(output.input, Some(call_input(HOOK_REWRITTEN_TO)));
        for firing in [input, output] {
            assert_eq!(firing.tool_kind.as_deref(), Some(HOOK_TOOL_KIND));
        }
    }

    #[derive(Debug, PartialEq)]
    struct Prompt {
        tool: ToolKey,
        scopes: Vec<String>,
        reason: Option<String>,
    }

    fn asked(tool: ToolKey, scope: String) -> Prompt {
        Prompt {
            tool,
            scopes: vec![scope],
            reason: Some(HOOK_ASK_REASON.to_owned()),
        }
    }

    /// Queues the answer before anything asks, so a call that prompts finds it
    /// waiting and one that does not leaves it unread.
    fn answered(
        mut ctx: ToolContext,
        answer: PermissionAnswer,
    ) -> (ToolContext, UnboundedReceiver<Envelope>) {
        let (event_tx, events) = unbounded_channel();
        let (answer_tx, answer_rx) = unbounded_channel();
        answer_tx
            .send(TaggedAnswer::new(TEST_ID, answer).encode())
            .unwrap();
        ctx.event_tx = EventSender::new(event_tx, 0);
        ctx.user_response_rx = Some(Arc::new(AsyncMutex::new(answer_rx)));
        (ctx, events)
    }

    fn prompts(events: &mut UnboundedReceiver<Envelope>) -> Vec<Prompt> {
        iter::from_fn(|| events.try_recv().ok())
            .filter_map(|envelope| match envelope.event {
                AgentEvent::PermissionRequest {
                    tool,
                    scopes,
                    reason,
                    ..
                } => Some(Prompt {
                    tool,
                    scopes,
                    reason,
                }),
                _ => None,
            })
            .collect()
    }

    fn ask_as_is(stage: HookStage, _value: &Value) -> Verdict {
        match stage {
            HookStage::Input => Verdict::Ask {
                reason: HOOK_ASK_REASON.into(),
                input: None,
            },
            HookStage::Output => Verdict::Unchanged,
        }
    }

    fn ask_with_a_rewrite(stage: HookStage, _value: &Value) -> Verdict {
        match stage {
            HookStage::Input => Verdict::Ask {
                reason: HOOK_ASK_REASON.into(),
                input: Some(call_input(HOOK_REWRITTEN_TO)),
            },
            HookStage::Output => Verdict::Unchanged,
        }
    }

    fn allow_ruled_ctx() -> ToolContext {
        ruled_ctx(
            &AgentMode::Build,
            ToolKey::native(HOOK_TOOL_NAME),
            Effect::Allow,
        )
    }

    fn yolo_ctx() -> ToolContext {
        let ctx = rules_ctx(&AgentMode::Build, Vec::new());
        ctx.permissions.set_session_yolo(Some(true));
        ctx
    }

    /// Escalating only ever makes a call harder to run: whatever would have
    /// let it through on its own, the user is asked, and their answer decides.
    #[test_case(build_ctx,       PermissionAnswer::AllowOnce, ran(HOOK_PLAIN)                     ; "a_default_allow_still_asks")]
    #[test_case(allow_ruled_ctx, PermissionAnswer::AllowOnce, ran(HOOK_PLAIN)                     ; "an_allow_rule_still_asks")]
    #[test_case(yolo_ctx,        PermissionAnswer::AllowOnce, ran(HOOK_PLAIN)                     ; "yolo_still_asks")]
    #[test_case(allow_ruled_ctx, PermissionAnswer::Deny,      PERMISSION_DENIED_PREFIX.to_owned() ; "the_user_can_refuse")]
    #[tokio::test]
    async fn an_input_ask_prompts_whatever_the_rules_allow(
        build: fn() -> ToolContext,
        answer: PermissionAnswer,
        expected_start: String,
    ) {
        let (ctx, mut events) = answered(build(), answer);
        let (ctx, _hook) = hooked_with(ctx, None, RecordingHook::answering(ask_as_is));
        let done = dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_PLAIN)).await;

        assert_eq!(
            prompts(&mut events),
            vec![asked(
                ToolKey::native(HOOK_TOOL_NAME),
                HOOK_PLAIN.to_owned()
            )]
        );
        let text = done.output.as_text();
        assert!(text.starts_with(&expected_start), "got: {text}");
    }

    /// The rewrite riding along with an ask is what the user approves and what
    /// runs, or approving one command would run another.
    #[tokio::test]
    async fn an_ask_with_a_rewrite_prompts_for_and_runs_the_rewrite() {
        let (ctx, mut events) = answered(build_ctx(), PermissionAnswer::AllowOnce);
        let (ctx, _hook) = hooked_with(ctx, None, RecordingHook::answering(ask_with_a_rewrite));
        let done = dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_PLAIN)).await;

        assert_eq!(
            prompts(&mut events),
            vec![asked(
                ToolKey::native(HOOK_TOOL_NAME),
                HOOK_REWRITTEN_TO.to_owned()
            )]
        );
        assert_eq!(done.output.as_text(), ran(HOOK_REWRITTEN_TO));
        assert_eq!(
            done.call.map(|c| c.input),
            Some(call_input(HOOK_REWRITTEN_TO))
        );
    }

    /// The queued allow is the control: were the user asked, the call would run.
    #[tokio::test]
    async fn a_deny_rule_refuses_an_ask_without_prompting() {
        let (ctx, mut events) = answered(
            denying_ctx(ToolKey::native(HOOK_TOOL_NAME)),
            PermissionAnswer::AllowOnce,
        );
        let (ctx, _hook) = hooked_with(ctx, None, RecordingHook::answering(ask_as_is));
        let done = dispatch(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_PLAIN)).await;

        assert!(done.is_error);
        let text = done.output.as_text();
        assert!(text.starts_with(PERMISSION_DENIED_PREFIX), "got: {text}");
        assert!(prompts(&mut events).is_empty());
    }

    fn moved_away(scope: &CallScope) -> MovedTrigger {
        scope
            .move_to(TaskHome {
                chat: MakiId::generate(),
                id: TEST_ID.to_owned(),
                plugin: Arc::from(HOOK_TOOL_NAME),
            })
            .unwrap()
    }

    /// The queued allow is the control: were the user asked, the call would run.
    #[tokio::test]
    async fn a_moved_call_asks_nobody() {
        let (mut ctx, mut events) = answered(build_ctx(), PermissionAnswer::AllowOnce);
        let scope = Arc::new(CallScope::new(TEST_ID.to_owned(), &CancelToken::none()));
        let _task = moved_away(&scope);
        ctx.call = Some(scope);
        let (ctx, _hook) = hooked_with(ctx, None, RecordingHook::answering(ask_as_is));
        let done = dispatch_nested(&ctx, HOOK_TOOL_NAME, &call_input(HOOK_PLAIN)).await;

        assert!(done.output.as_text().starts_with(PERMISSION_DENIED_PREFIX));
        assert!(prompts(&mut events).is_empty());
    }

    #[tokio::test]
    async fn a_move_withdraws_the_ask_and_frees_the_prompt_channel() {
        let (event_tx, mut events) = unbounded_channel();
        let (_answer_tx, answer_rx) = unbounded_channel::<String>();
        let mut ctx = build_ctx();
        ctx.event_tx = EventSender::new(event_tx, 0);
        let channel = Arc::new(AsyncMutex::new(answer_rx));
        ctx.user_response_rx = Some(Arc::clone(&channel));
        let scope = Arc::new(CallScope::new(TEST_ID.to_owned(), &CancelToken::none()));
        ctx.call = Some(Arc::clone(&scope));
        let (ctx, _hook) = hooked_with(ctx, None, RecordingHook::answering(ask_as_is));

        let input = call_input(HOOK_PLAIN);
        let mut done = pin!(dispatch_nested(&ctx, HOOK_TOOL_NAME, &input));
        assert!(done.as_mut().now_or_never().is_none());
        assert_eq!(prompts(&mut events).len(), 1);

        let _task = moved_away(&scope);
        let done = done.await;
        assert!(done.output.as_text().starts_with(PERMISSION_DENIED_PREFIX));
        assert!(channel.try_lock().is_ok());
    }

    /// The wait on the prompt finds the answer and the cancel at once, and the
    /// answer counts.
    #[test_case(build_ctx,      HOOK_TOOL_NAME ; "a_native_tool")]
    #[test_case(mcp_route_ctx,  PROBE_WIRE     ; "an_mcp_tool")]
    #[test_case(host_route_ctx, CLIENT_NAME    ; "a_host_tool")]
    #[tokio::test]
    async fn an_allow_that_ties_with_a_cancel_starts_nothing(
        build: fn() -> ToolContext,
        name: &str,
    ) {
        let (event_tx, mut events) = unbounded_channel();
        let (answer_tx, answer_rx) = unbounded_channel();
        let (trigger, cancel) = CancelToken::new();
        let mut ctx = build();
        ctx.event_tx = EventSender::new(event_tx, 0);
        ctx.user_response_rx = Some(Arc::new(AsyncMutex::new(answer_rx)));
        ctx.cancel = cancel;
        let (ctx, _hook) = hooked_with(ctx, None, RecordingHook::answering(ask_as_is));

        let input = call_input(HOOK_PLAIN);
        let mut call = pin!(dispatch(&ctx, name, &input));
        assert!(call.as_mut().now_or_never().is_none());
        assert_eq!(prompts(&mut events).len(), 1);
        answer_tx
            .send(TaggedAnswer::new(TEST_ID, PermissionAnswer::AllowOnce).encode())
            .unwrap();
        trigger.cancel();
        let done = call.await;

        assert!(done.is_error);
        assert_eq!(done.output.as_text(), ERROR_CANCELLED);
        assert!(done.output.loaded_tools().is_empty());
    }

    /// The server never answers. What the call loaded stays on its result, which
    /// the next request reads it from.
    #[tokio::test]
    async fn a_cancel_ends_the_wait_for_an_mcp_server() {
        let (trigger, cancel) = CancelToken::new();
        let mut ctx = mcp_ctx(&silent_session(&[(PROBE_QUALIFIED, "")]));
        ctx.cancel = cancel;

        let input = json!({});
        let mut call = pin!(dispatch(&ctx, PROBE_WIRE, &input));
        assert!(call.as_mut().now_or_never().is_none());
        trigger.cancel();
        let done = call.now_or_never().expect(HELD_BY_THE_SERVER);

        assert!(done.is_error);
        assert_eq!(done.output.as_text(), ERROR_CANCELLED);
        assert_eq!(done.output.loaded_tools(), [PROBE_WIRE]);
    }

    fn scopeless_route_ctx() -> ToolContext {
        let mut ctx = build_ctx();
        ctx.registry = registered(mock_tool_with_schema(
            SCOPELESS_TOOL_NAME,
            ToolAudience::all(),
            serde_json::json!({"type": "object"}),
        ));
        ctx
    }

    fn search_input() -> Value {
        serde_json::json!({ SEARCH_QUERY_FIELD: SEARCH_QUERY })
    }

    /// A route with no scopes of its own still has to put the ask in front of
    /// the user, so the input stands in as the scope.
    #[test_case(host_route_ctx,      CLIENT_NAME,           ToolKey::native(CLIENT_NAME),           call_input(HOOK_PLAIN) ; "a_host_tool")]
    #[test_case(scopeless_route_ctx, SCOPELESS_TOOL_NAME,   ToolKey::native(SCOPELESS_TOOL_NAME),   call_input(HOOK_PLAIN) ; "a_native_tool_without_scopes")]
    #[test_case(mcp_route_ctx,       PROBE_WIRE,            ToolKey::parse(PROBE_QUALIFIED).unwrap(), call_input(HOOK_PLAIN) ; "an_mcp_tool")]
    #[test_case(mcp_route_ctx,       TOOL_SEARCH_TOOL_NAME, ToolKey::native(TOOL_SEARCH_TOOL_NAME), search_input()         ; "tool_search")]
    #[tokio::test]
    async fn an_ask_on_a_route_without_scopes_prompts_on_the_input(
        build: fn() -> ToolContext,
        name: &str,
        tool: ToolKey,
        input: Value,
    ) {
        let (ctx, mut events) = answered(build(), PermissionAnswer::AllowOnce);
        ctx.registry.set_hook(RecordingHook::answering(ask_as_is));
        dispatch(&ctx, name, &input).await;

        assert_eq!(prompts(&mut events), vec![asked(tool, input.to_string())]);
    }

    #[tokio::test]
    async fn local_tool_shadows_registry_and_maps_errors() {
        let mut ctx = local_ctx(SHADOWED_NAME, |input| {
            Ok(format!("local:{}", input["path"]))
        });
        ctx.registry = registry_with(&[SHADOWED_NAME]);
        let done = dispatch(&ctx, SHADOWED_NAME, &serde_json::json!({"path": "/a"})).await;
        assert!(!done.is_error);
        assert_eq!(done.output.as_text(), r#"local:"/a""#);

        let ctx = local_ctx("boom", |_| Err("nope".into()));
        let done = dispatch(&ctx, "boom", &serde_json::json!({})).await;
        assert!(done.is_error);
        assert_eq!(done.output.as_text(), "nope");
    }

    /// The host answers for `name` of `plugin` with the id of the call.
    fn standing_in(name: &str, plugin: &'static str) -> ToolContext {
        let mut ctx = build_ctx();
        let answers = local_tool(ToolAudience::MAIN, |_, ctx| {
            Box::pin(async move { Ok(ctx.tool_use_id.unwrap_or_default()) })
        });
        let stand_in = LocalTool {
            stands_in_for: Some(plugin),
            ..answers
        };
        ctx.local_tools = Arc::new(HashMap::from([(name.to_owned(), stand_in)]));
        ctx.registry = registry_with(&[SHADOWED_NAME]);
        ctx
    }

    fn stand_in_ctx() -> ToolContext {
        standing_in(HOOK_TOOL_NAME, TEST_PLUGIN)
    }

    /// The mock of the registry answers with nothing. Scripts read either as the
    /// tool of the plugin.
    #[test_case(TEST_PLUGIN, TEST_ID ; "the_plugins_tool")]
    #[test_case(CLIENT_NAME, "" ; "a_replacement_of_another_plugin")]
    #[tokio::test]
    async fn a_host_stands_in_for_the_tool_of_one_plugin(plugin: &'static str, answer: &str) {
        let ctx = standing_in(SHADOWED_NAME, plugin);
        let done = dispatch(&ctx, SHADOWED_NAME, &json!({})).await;

        assert!(!done.is_error);
        assert_eq!(done.output.as_text(), answer);
        let listed = callable(&ctx);
        let sources = listed.iter().map(|tool| (&*tool.name, tool.source));
        assert_eq!(
            sources.collect::<Vec<_>>(),
            [(SHADOWED_NAME, SOURCE_NATIVE)]
        );
    }

    #[tokio::test]
    async fn a_stand_in_stays_away_with_the_tool_the_user_disabled() {
        let mut ctx = standing_in(SHADOWED_NAME, TEST_PLUGIN);
        ctx.tool_filter = Arc::new(ToolFilter::Only(Vec::new()));
        let done = dispatch(&ctx, SHADOWED_NAME, &json!({})).await;

        assert!(done.is_error);
        assert!(done.output.as_text().contains(UNKNOWN_TOOL_PREFIX));
    }

    /// A plugin that calls the tool with a `timeout` gets its error then.
    #[tokio::test]
    async fn a_stand_in_ends_at_the_deadline_of_its_call() {
        let mut ctx = standing_in(SHADOWED_NAME, TEST_PLUGIN);
        let never = LocalTool {
            stands_in_for: Some(TEST_PLUGIN),
            ..local_tool(ToolAudience::MAIN, |_, _| Box::pin(pending()))
        };
        ctx.local_tools = Arc::new(HashMap::from([(SHADOWED_NAME.to_owned(), never)]));
        ctx.deadline = Deadline::after(Duration::ZERO);
        let done = dispatch(&ctx, SHADOWED_NAME, &json!({})).await;

        assert!(done.is_error);
        assert_eq!(done.output.as_text(), DEADLINE_EXCEEDED);
    }

    #[tokio::test]
    async fn nested_call_instructions_surface_once_on_the_model_call() {
        let mut ctx = stub_ctx(&AgentMode::Build);
        ctx.local_tools = Arc::new(HashMap::from([
            (
                INSTRUCTED_TOOL.to_owned(),
                local_tool(ToolAudience::all(), |_, ctx| {
                    Box::pin(async move {
                        ctx.call_instructions.record(vec![InstructionBlock {
                            path: INSTRUCTION_PATH.into(),
                            content: INSTRUCTION_CONTENT.into(),
                        }]);
                        Ok(CHILD_TEXT.into())
                    })
                }),
            ),
            (
                PARENT_TOOL.to_owned(),
                local_tool(ToolAudience::all(), |_, ctx| {
                    Box::pin(async move {
                        let child =
                            dispatch_nested(&ctx, INSTRUCTED_TOOL, &serde_json::json!({})).await;
                        Ok(child.output.as_text())
                    })
                }),
            ),
        ]));

        let done = dispatch(&ctx, PARENT_TOOL, &serde_json::json!({})).await;
        let text = done.output.as_text();
        assert_eq!(done.output.instructions().map(<[_]>::len), Some(1));
        assert!(text.starts_with(CHILD_TEXT));
        assert_eq!(
            text.matches(INSTRUCTION_CONTENT).count(),
            1,
            "the parent forwards the child's text verbatim, so a block in it would show twice"
        );
        assert!(ctx.call_instructions.take().is_empty());
        assert!(
            ctx.loaded_instructions
                .contains(&PathBuf::from(INSTRUCTION_PATH)),
            "attaching is what marks the file seen"
        );
    }

    #[tokio::test]
    async fn sibling_model_calls_carry_a_found_file_once() {
        let mut ctx = stub_ctx(&AgentMode::Build);
        ctx.local_tools = Arc::new(HashMap::from([(
            INSTRUCTED_TOOL.to_owned(),
            local_tool(ToolAudience::all(), |_, ctx| {
                Box::pin(async move {
                    ctx.call_instructions.record(vec![InstructionBlock {
                        path: INSTRUCTION_PATH.into(),
                        content: INSTRUCTION_CONTENT.into(),
                    }]);
                    Ok(CHILD_TEXT.into())
                })
            }),
        )]));
        let sibling = |ctx: &ToolContext| ToolContext {
            call_instructions: CallInstructions::default(),
            ..ctx.clone()
        };

        let first = dispatch(&sibling(&ctx), INSTRUCTED_TOOL, &serde_json::json!({})).await;
        let second = dispatch(&sibling(&ctx), INSTRUCTED_TOOL, &serde_json::json!({})).await;
        assert_eq!(first.output.instructions().map(<[_]>::len), Some(1));
        assert!(
            second.output.instructions().is_none(),
            "both found the file before either was marked; only the first attaches"
        );
    }

    #[tokio::test]
    async fn functions_prefixed_name_dispatches_to_canonical_tool() {
        let ctx = local_ctx("ok", |_| Ok("ran".into()));
        let done = dispatch(&ctx, "functions.ok", &serde_json::json!({})).await;
        assert!(!done.is_error);
        assert_eq!(done.output.as_text(), "ran");
    }

    #[tokio::test]
    async fn local_tool_notify_emits_tool_start_with_raw_input() {
        let (tx, mut rx) = unbounded_channel::<Envelope>();
        let event_tx = crate::EventSender::new(tx, 0);
        let mut ctx =
            crate::tools::test_support::stub_ctx_with(&AgentMode::Build, Some(&event_tx), None);
        ctx.local_tools = Arc::new(HashMap::from([(
            "local_echo".to_owned(),
            local_tool(ToolAudience::all(), |input: Value, _ctx| {
                let out = input.to_string();
                Box::pin(async move { Ok(out) })
            }),
        )]));

        let input = serde_json::json!({"path": "/a"});
        let done = dispatch(&ctx, "local_echo", &input).await;
        assert!(!done.is_error);

        let envelope = rx
            .try_recv()
            .expect("ToolStart must be emitted before the tool completes");
        let AgentEvent::ToolStart(start) = envelope.event else {
            panic!("expected ToolStart, got {:?}", envelope.event);
        };
        assert_eq!(start.tool.as_ref(), "local_echo");
        assert_eq!(start.summary, "local_echo");
        assert_eq!(start.raw_input, Some(input));
    }

    /// The mock tool of the registry heads its calls so, whoever runs them.
    #[tokio::test]
    async fn a_local_tool_takes_the_header_of_the_tool_it_shadows() {
        let (tx, mut rx) = unbounded_channel::<Envelope>();
        let mut ctx = local_ctx(SHADOWED_NAME, |_| Ok(String::new()));
        ctx.event_tx = EventSender::new(tx, 0);
        ctx.registry = registry_with(&[SHADOWED_NAME]);

        dispatch(&ctx, SHADOWED_NAME, &serde_json::json!({})).await;

        let AgentEvent::ToolStart(start) = rx.try_recv().unwrap().event else {
            panic!("the start comes ahead of the rest");
        };
        assert_eq!(start.tool.as_ref(), SHADOWED_NAME);
        assert_eq!(start.summary, MOCK_HEADER);
    }

    #[tokio::test]
    async fn tool_search_routes_and_loads_matches() {
        let mcp = stub_mcp(&[PROBE_QUALIFIED]);
        let done = dispatch(
            &mcp_ctx(&mcp),
            TOOL_SEARCH_TOOL_NAME,
            &serde_json::json!({"query": "probe"}),
        )
        .await;
        assert!(!done.is_error, "got: {}", done.output.as_text());
        assert_eq!(done.tool.as_ref(), TOOL_SEARCH_TOOL_NAME);
        assert!(done.output.as_text().contains(PROBE_WIRE));

        let mut tools = serde_json::json!([]);
        mcp.extend_tools(&mut tools, ToolDeferral::Client);
        assert!(
            tool_names(&tools).contains(&PROBE_WIRE),
            "searched tool must join the next request"
        );
    }

    #[test_case(serde_json::json!({"query": "  "}) ; "blank_query")]
    #[test_case(serde_json::json!({}) ; "missing_query")]
    #[tokio::test]
    async fn tool_search_bad_query_is_error_event(input: Value) {
        let done = dispatch(
            &mcp_ctx(&stub_mcp(&[PROBE_QUALIFIED])),
            TOOL_SEARCH_TOOL_NAME,
            &input,
        )
        .await;
        assert!(done.is_error);
        assert_eq!(done.output.as_text(), crate::mcp::SEARCH_EMPTY_QUERY);
    }

    /// Lua draws a batch child from `routed_view`, so the standalone call
    /// must emit the same summary and body format.
    #[test_case(TOOL_SEARCH_TOOL_NAME, search_input(), SEARCH_QUERY,     true  ; "tool_search_shows_query_as_markdown")]
    #[test_case(PROBE_WIRE,            json!({}),      "mcp: srv.probe", false ; "mcp_tool_shows_qualified_name_as_plain")]
    #[tokio::test]
    async fn routed_view_matches_the_dispatched_call(
        name: &str,
        input: Value,
        summary: &str,
        markdown: bool,
    ) {
        let view = routed_view(name, &input).expect("routed name");
        assert_eq!(view.summary, summary);
        assert_eq!(view.markdown, markdown);

        let (tx, mut events) = unbounded_channel();
        let ctx = with_mcp(
            stub_ctx_with(&AgentMode::Build, Some(&EventSender::new(tx, 0)), None),
            &stub_mcp(&[PROBE_QUALIFIED]),
        );
        let done = dispatch(&ctx, name, &input).await;
        let start = iter::from_fn(|| events.try_recv().ok())
            .find_map(|envelope| match envelope.event {
                AgentEvent::ToolStart(start) => Some(start),
                _ => None,
            })
            .expect("ToolStart is emitted");
        assert_eq!(start.summary, view.summary);
        assert_eq!(done.output.is_markdown(), view.markdown);
    }

    #[tokio::test]
    async fn calling_deferred_mcp_tool_loads_it_and_records_the_load_in_its_result() {
        let mcp = stub_mcp(&[PROBE_QUALIFIED]);
        let done = dispatch(&mcp_ctx(&mcp), PROBE_WIRE, &serde_json::json!({})).await;
        assert_eq!(done.tool.as_ref(), PROBE_QUALIFIED, "must route to MCP");
        assert_eq!(done.output.loaded_tools(), [PROBE_WIRE]);

        let mut tools = serde_json::json!([]);
        mcp.extend_tools(&mut tools, ToolDeferral::Client);
        assert_eq!(
            tool_names(&tools),
            vec![PROBE_WIRE],
            "called tool must join the next request"
        );
    }

    /// `McpSession::new` rebuilds the loaded set from history, which holds no
    /// nested call, so loading one here would make the live tool array differ
    /// from the resumed one.
    #[test_case(PROBE_WIRE, serde_json::json!({}), PROBE_QUALIFIED ; "tool_call")]
    #[test_case(TOOL_SEARCH_TOOL_NAME, serde_json::json!({"query": "probe"}), TOOL_SEARCH_TOOL_NAME ; "tool_search")]
    #[tokio::test]
    async fn nested_call_reaches_mcp_without_loading_anything(
        name: &str,
        input: Value,
        routed: &str,
    ) {
        let mcp = stub_mcp(&[PROBE_QUALIFIED]);
        let done = dispatch_nested(&mcp_ctx(&mcp), name, &input).await;
        assert_eq!(done.tool.as_ref(), routed, "must route to MCP");
        assert!(done.output.loaded_tools().is_empty());

        let mut tools = serde_json::json!([]);
        mcp.extend_tools(&mut tools, ToolDeferral::Client);
        assert_eq!(
            tool_names(&tools),
            vec![TOOL_SEARCH_TOOL_NAME],
            "a nested call must not change the next request"
        );
    }

    #[tokio::test]
    async fn denied_mcp_call_does_not_load_definition() {
        let mcp = stub_mcp(&[PROBE_QUALIFIED]);
        let ctx = with_mcp(denying_ctx(ToolKey::parse(PROBE_QUALIFIED).unwrap()), &mcp);
        let done = dispatch(&ctx, PROBE_WIRE, &serde_json::json!({})).await;
        assert!(done.is_error);
        assert!(
            done.output.as_text().starts_with(PERMISSION_DENIED_PREFIX),
            "got: {}",
            done.output.as_text()
        );

        let mut tools = serde_json::json!([]);
        mcp.extend_tools(&mut tools, ToolDeferral::Client);
        assert_eq!(
            tool_names(&tools),
            vec![TOOL_SEARCH_TOOL_NAME],
            "denied call must not load the definition"
        );
    }

    #[tokio::test]
    async fn local_tool_named_tool_search_shadows_mcp_search() {
        let mcp = stub_mcp(&[PROBE_QUALIFIED]);
        let ctx = with_mcp(
            local_ctx(TOOL_SEARCH_TOOL_NAME, |_| Ok("local wins".into())),
            &mcp,
        );
        let done = dispatch(
            &ctx,
            TOOL_SEARCH_TOOL_NAME,
            &serde_json::json!({"query": "probe"}),
        )
        .await;
        assert_eq!(done.output.as_text(), "local wins");
    }

    #[test]
    fn telemetry_source_names_the_plugin_for_registry_tools() {
        let mut ctx = mcp_ctx(&stub_mcp(&[PROBE_QUALIFIED, OTHER_QUALIFIED]));
        ctx.registry = registry_with(&[PROBE_WIRE]);
        assert_eq!(resolve(&ctx, PROBE_WIRE).route.source(), TEST_PLUGIN_SOURCE);
        assert_eq!(resolve(&ctx, OTHER_WIRE).route.source(), SOURCE_MCP);
    }

    #[test]
    fn resolve_prefers_local_over_registry_and_registry_over_mcp() {
        let mcp = stub_mcp(&[PROBE_QUALIFIED]);
        let mut ctx = with_mcp(local_ctx(PROBE_WIRE, |_| Ok(String::new())), &mcp);
        ctx.registry = registry_with(&[PROBE_WIRE]);

        assert!(matches!(resolve(&ctx, PROBE_WIRE).route, Route::Local(_)));

        ctx.local_tools = Arc::default();
        assert!(matches!(resolve(&ctx, PROBE_WIRE).route, Route::Native(_)));

        ctx.registry = Arc::new(ToolRegistry::new());
        assert!(matches!(resolve(&ctx, PROBE_WIRE).route, Route::Mcp(..)));
    }

    fn callable_names(ctx: &ToolContext) -> Vec<String> {
        callable(ctx).into_iter().map(|c| c.name).collect()
    }

    /// A deferred MCP tool is missing from the request's tool array and is still
    /// a name the sandbox may bind.
    #[test]
    fn callable_lists_host_and_deferred_mcp_names() {
        let mcp = stub_mcp(&[PROBE_QUALIFIED, OTHER_QUALIFIED]);
        let ctx = with_mcp(local_ctx(CLIENT_NAME, |_| Ok(String::new())), &mcp);
        assert_eq!(
            callable_names(&ctx),
            [CLIENT_NAME, OTHER_WIRE, PROBE_WIRE, TOOL_SEARCH_TOOL_NAME]
        );
    }

    /// A shadowed name appears once, described by whatever `resolve` picks:
    /// listing it under the loser's audience is how a script gets handed a tool
    /// its own audience was denied.
    #[test]
    fn callable_describes_a_shadowed_name_by_what_dispatch_runs() {
        let mcp = stub_mcp(&[PROBE_QUALIFIED]);
        let mut ctx = with_mcp(local_ctx(PROBE_WIRE, |_| Ok(String::new())), &mcp);
        ctx.registry = registry_with(&[PROBE_WIRE]);

        let probe = |ctx: &ToolContext| {
            let all = callable(ctx);
            assert_eq!(all.iter().filter(|c| c.name == PROBE_WIRE).count(), 1);
            all.into_iter()
                .find(|c| c.name == PROBE_WIRE)
                .expect("the name is dispatchable")
        };
        assert_eq!(probe(&ctx).source, SOURCE_LOCAL);

        ctx.local_tools = Arc::default();
        let native = probe(&ctx);
        assert_eq!(native.source, SOURCE_NATIVE);
        assert!(native.schema.is_some(), "registry tools carry their schema");
    }

    /// The sandbox gets the same tools the request's array does. Otherwise a
    /// tool the user disabled, or one the host cannot service (ACP without
    /// form elicitation drops `question`), comes back through a script.
    #[test_case(&[PROBE_WIRE], &[]           ; "config_disabled")]
    #[test_case(&[],           &[PROBE_WIRE] ; "host_excluded")]
    #[tokio::test]
    async fn callable_drops_what_the_requests_filter_dropped(disabled: &[&str], excluded: &[&str]) {
        let mut ctx = stub_ctx(&AgentMode::Build);
        ctx.registry = registry_with(&[PROBE_WIRE, OTHER_WIRE]);
        ctx.config.disabled_tools = disabled.iter().map(|n| (*n).to_owned()).collect();
        let tools = RequestTools::build(
            &ctx.registry,
            &Vars::new(),
            &ctx.model,
            &ctx.config,
            excluded,
            false,
            false,
        )
        .await;
        ctx.tool_filter = Arc::clone(tools.filter());

        assert_eq!(tool_names(tools.definitions()), [OTHER_WIRE]);
        assert_eq!(callable_names(&ctx), [OTHER_WIRE]);
    }

    /// The filter gates dispatch, not only the list the sandbox sees, or a
    /// plugin pricing a session by the array it hands over would pay for less
    /// than the session reaches.
    #[tokio::test]
    async fn dispatch_refuses_a_registry_name_the_filter_left_out() {
        let mut ctx = stub_ctx(&AgentMode::Build);
        ctx.registry = registry_with(&[PROBE_WIRE, OTHER_WIRE]);
        ctx.tool_filter = Arc::new(ToolFilter::Only(vec![OTHER_WIRE.to_owned()]));

        let done = dispatch(&ctx, PROBE_WIRE, &serde_json::json!({})).await;

        assert!(done.is_error);
        assert!(done.output.as_text().starts_with(UNKNOWN_TOOL_PREFIX));
    }

    /// A host that trims the array it publishes (a Lua caller passing `except`)
    /// has answered for the sandbox too, because the filter comes off that same
    /// array.
    #[test]
    fn callable_drops_a_name_the_published_array_left_out() {
        let mut ctx = stub_ctx(&AgentMode::Build);
        ctx.registry = registry_with(&[PROBE_WIRE, OTHER_WIRE]);
        let tools = RequestTools::assembled(
            serde_json::json!([{ TOOL_NAME_FIELD: OTHER_WIRE }]),
            &ctx.config,
            &ctx.model,
        );
        ctx.tool_filter = Arc::clone(tools.filter());

        assert_eq!(callable_names(&ctx), [OTHER_WIRE]);
    }

    /// Losing on audience is not the same as freeing the name: MCP publishing
    /// the wire name of a gated registry tool must not become a way around it.
    #[test]
    fn mcp_cannot_republish_a_name_the_registry_gated() {
        let mut ctx = mcp_ctx(&stub_mcp(&[PROBE_QUALIFIED]));
        ctx.registry = registered(mock_tool(PROBE_WIRE, ToolAudience::MAIN));
        ctx.audience = ToolAudience::GENERAL_SUB;
        assert!(!callable_names(&ctx).contains(&PROBE_WIRE.to_owned()));
    }

    /// A host tool this session's audience excludes is not a callable name, even
    /// though `resolve` would route to it.
    #[test]
    fn callable_drops_names_this_audience_cannot_reach() {
        let mut ctx = stub_ctx(&AgentMode::Build);
        ctx.local_tools = Arc::new(HashMap::from([(
            CLIENT_NAME.to_owned(),
            local_tool(ToolAudience::MAIN, |_, _| {
                Box::pin(async { Ok(String::new()) })
            }),
        )]));
        assert_eq!(callable_names(&ctx), [CLIENT_NAME]);

        ctx.audience = ToolAudience::GENERAL_SUB;
        assert!(callable_names(&ctx).is_empty());
    }

    #[test_case("srv.get_docs", "srv__get_docs", None                  ; "identifier_needs_no_alias")]
    #[test_case("srv.get-docs", "srv__get-docs", Some("srv__get_docs") ; "hyphen_becomes_underscore")]
    fn alias_is_set_only_when_the_name_is_not_an_identifier(
        qualified: &str,
        wire: &str,
        expected: Option<&str>,
    ) {
        let ctx = mcp_ctx(&stub_mcp(&[qualified]));
        let entry = callable(&ctx)
            .into_iter()
            .find(|c| c.name == wire)
            .expect("the published tool is callable");
        assert_eq!(entry.alias.as_deref(), expected);
    }

    /// Two names collapsing onto one alias would silently point a caller at the
    /// wrong tool, so neither gets one.
    #[test]
    fn colliding_aliases_are_dropped() {
        let ctx = mcp_ctx(&stub_mcp(&["srv.get-docs", "srv.get_docs"]));
        assert!(callable(&ctx).iter().all(|c| c.alias.is_none()));
    }

    /// The model only fixes names it recognizes, so it hears back what it sent.
    #[test_case(None, "nonexistent.tool", false ; "without_mcp")]
    #[test_case(Some(PROBE_QUALIFIED), OTHER_WIRE, true ; "unpublished_wire_name")]
    #[tokio::test]
    async fn unknown_tool_errors_and_echoes_the_name_verbatim(
        published: Option<&str>,
        name: &str,
        server_gone: bool,
    ) {
        let mcp = published.map(|tool| stub_mcp(&[tool]));
        let ctx = match &mcp {
            Some(mcp) => mcp_ctx(mcp),
            None => stub_ctx(&AgentMode::Build),
        };
        let done = dispatch(&ctx, name, &serde_json::json!({})).await;
        assert!(done.is_error);
        assert_eq!(done.tool.as_ref(), UNKNOWN_MCP);
        let text = done.output.as_text();
        assert!(text.starts_with(UNKNOWN_TOOL_PREFIX), "got: {text}");
        assert!(text.contains(name), "got: {text}");
        assert_eq!(text.contains(MCP_SERVER_GONE), server_gone, "got: {text}");
        assert_eq!(
            text.contains(NOT_CALLABLE_HERE),
            !server_gone,
            "got: {text}"
        );
    }

    /// Outside the project only a rule lets the write through, since there is
    /// nobody to ask. Plan mode blocks even what a rule allows.
    #[test_case(AgentMode::Build, None, INSIDE_ROOT, true ; "inside_the_project")]
    #[test_case(AgentMode::Build, None, OUTSIDE_ROOT, false ; "outside_needs_a_prompt")]
    #[test_case(AgentMode::Build, Some(Effect::Allow), OUTSIDE_ROOT, true ; "outside_allowed_by_rule")]
    #[test_case(AgentMode::Build, Some(Effect::Deny), INSIDE_ROOT, false ; "inside_denied_by_rule")]
    #[test_case(AgentMode::Plan(PathBuf::from(PLAN_PATH)), Some(Effect::Allow), INSIDE_ROOT, false ; "plan_mode")]
    fn silent_mutation_needs_no_prompt(
        mode: AgentMode,
        rule: Option<Effect>,
        path: &str,
        allowed: bool,
    ) {
        let ctx = match rule {
            Some(effect) => ruled_ctx(&mode, ToolKey::native(WRITE_TOOL), effect),
            None => rules_ctx(&mode, Vec::new()),
        };
        let result = silent_mutation_check(&ctx, WRITE_TOOL, path);
        assert_eq!(result.is_ok(), allowed, "got {result:?}");
    }

    /// Such a rule is no rule of the session any more, and maki has not loaded the file
    /// again.
    #[tokio::test]
    async fn silent_mutation_goes_by_an_allow_that_was_just_saved() {
        let _home = isolated_home();
        let ctx = rules_ctx(&AgentMode::Build, Vec::new());
        assert!(silent_mutation_check(&ctx, WRITE_TOOL, OUTSIDE_ROOT).is_err());
        let (answer_tx, answers) = unbounded_channel();
        let answer = TaggedAnswer::new(TEST_ID, PermissionAnswer::AllowAlwaysGlobal);
        answer_tx.send(answer.encode()).unwrap();
        let (event_tx, _events) = unbounded_channel();
        ctx.permissions
            .enforce(
                &ToolKey::native(WRITE_TOOL),
                &PermissionScopes::single(OUTSIDE_ROOT.to_owned()),
                None,
                &EventSender::new(event_tx, 0),
                Some(&AsyncMutex::new(answers)),
                TEST_ID,
                &CancelToken::none(),
                None,
                None,
                None,
            )
            .await
            .unwrap();

        assert!(ctx.permissions.session_rules_snapshot().is_empty());
        let result = silent_mutation_check(&ctx, WRITE_TOOL, OUTSIDE_ROOT);
        assert!(result.is_ok(), "got {result:?}");
    }

    #[test]
    fn silent_mutation_refused_while_hooked() {
        let ctx = rules_ctx(&AgentMode::Build, Vec::new());
        ctx.registry
            .set_hook(RecordingHook::never_answering(&[HookStage::Input]));
        assert!(silent_mutation_check(&ctx, WRITE_TOOL, INSIDE_ROOT).is_err());
    }

    /// Plan mode puts MCP behind the user, it does not block it outright. An
    /// allow rule is the user's answer already, so the call goes through.
    #[tokio::test]
    async fn mcp_tool_allowed_by_rule_in_plan_mode() {
        let plan = AgentMode::Plan(PathBuf::from(PLAN_PATH));
        let ctx = with_mcp(
            ruled_ctx(
                &plan,
                ToolKey::parse(PROBE_QUALIFIED).unwrap(),
                Effect::Allow,
            ),
            &stub_mcp(&[PROBE_QUALIFIED]),
        );
        let done = dispatch(&ctx, PROBE_WIRE, &serde_json::json!({})).await;
        // The stub transport fails every call, so a successful run surfaces
        // its error: the proof the call was neither plan-blocked nor
        // permission-denied and actually reached MCP.
        assert_eq!(done.tool.as_ref(), PROBE_QUALIFIED, "must route to MCP");
        let text = done.output.as_text();
        assert!(
            !text.starts_with(PERMISSION_DENIED_PREFIX)
                && text != crate::tools::PLAN_WRITE_RESTRICTED,
            "plan mode must not block or deny the call, got: {text}"
        );
        let mut tools = serde_json::json!([]);
        ctx.mcp
            .as_ref()
            .unwrap()
            .extend_tools(&mut tools, ToolDeferral::Client);
        assert!(
            tool_names(&tools).contains(&&PROBE_WIRE.to_owned()[..]),
            "a permitted plan-mode call must load the definition"
        );
    }

    /// An MCP server can write without announcing it, so a plan-mode session
    /// asks first even where everything else is approved automatically. The
    /// stub has no channel to ask on, hence the denial below.
    #[tokio::test]
    async fn mcp_tool_in_plan_mode_is_never_auto_approved() {
        let plan = AgentMode::Plan(PathBuf::from(PLAN_PATH));
        let ctx = with_mcp(stub_ctx(&plan), &stub_mcp(&[PROBE_QUALIFIED]));
        let done = dispatch(&ctx, PROBE_WIRE, &serde_json::json!({})).await;
        assert!(done.is_error);
        let text = done.output.as_text();
        assert!(text.starts_with(PERMISSION_DENIED_PREFIX), "got: {text}");
        assert!(done.output.loaded_tools().is_empty());
        let mut tools = serde_json::json!([]);
        ctx.mcp
            .as_ref()
            .unwrap()
            .extend_tools(&mut tools, ToolDeferral::Client);
        assert!(
            !tool_names(&tools).contains(&&PROBE_WIRE.to_owned()[..]),
            "an unapproved call must not load the definition"
        );
    }

    #[tokio::test]
    async fn mcp_tool_denied_by_rule_in_plan_mode() {
        let plan = AgentMode::Plan(PathBuf::from(PLAN_PATH));
        let ctx = with_mcp(
            ruled_ctx(
                &plan,
                ToolKey::parse(PROBE_QUALIFIED).unwrap(),
                Effect::Deny,
            ),
            &stub_mcp(&[PROBE_QUALIFIED]),
        );
        let done = dispatch(&ctx, PROBE_WIRE, &serde_json::json!({})).await;
        assert!(done.is_error, "plan mode must not bypass deny rules");
        assert!(
            done.output.as_text().starts_with(PERMISSION_DENIED_PREFIX),
            "got: {}",
            done.output.as_text()
        );
    }

    #[tokio::test]
    async fn permission_denial_short_circuits_execute() {
        let mut ctx = denying_ctx(ToolKey::native(GUARDED_TOOL_NAME));
        ctx.registry = registered(Arc::new(GuardedMock));

        let done = dispatch(&ctx, GUARDED_TOOL_NAME, &serde_json::json!({})).await;

        assert!(done.is_error, "permission denial must produce error event");
        assert!(
            done.output.as_text().starts_with(PERMISSION_DENIED_PREFIX),
            "error should be the permission-denied message, got: {}",
            done.output.as_text()
        );
    }

    /// We measure the pause on the call's deadline instead of racing the tool
    /// against a tiny budget, so a slow machine can't fail this.
    #[tokio::test]
    async fn time_on_a_permission_prompt_does_not_spend_the_deadline() {
        let mut ctx = rules_ctx(&AgentMode::Build, Vec::new());
        ctx.registry = registered(Arc::new(GuardedMock));
        let (event_tx, mut events) = unbounded_channel();
        let (answer_tx, answer_rx) = unbounded_channel();
        ctx.event_tx = EventSender::new(event_tx, 0);
        ctx.user_response_rx = Some(Arc::new(AsyncMutex::new(answer_rx)));
        ctx.deadline = Deadline::after(HOOK_CALL_DEADLINE);
        let at = ctx.deadline.at().expect("the call has a deadline");

        let user = async {
            while !matches!(
                events.recv().await.unwrap().event,
                AgentEvent::PermissionRequest { .. }
            ) {}
            sleep(PROMPT_THINK_TIME).await;
            answer_tx
                .send(TaggedAnswer::new(TEST_ID, PermissionAnswer::AllowOnce).encode())
                .unwrap();
        };
        let input = serde_json::json!({});
        let (done, ()) = tokio::join!(dispatch(&ctx, GUARDED_TOOL_NAME, &input), user);

        assert!(!done.is_error, "got: {}", done.output.as_text());
        let moved = ctx.deadline.at().expect("the call has a deadline");
        assert!(
            moved - at >= PROMPT_THINK_TIME,
            "the prompt ate into the call's budget"
        );
    }

    #[derive(Default)]
    struct StartProbe {
        started: Arc<AtomicBool>,
        executed: Arc<AtomicBool>,
    }

    struct StartProbeInvocation {
        started: Arc<AtomicBool>,
        executed: Arc<AtomicBool>,
    }

    impl ToolInvocation for StartProbeInvocation {
        fn start_header(&self) -> HeaderFuture {
            HeaderFuture::Ready(HeaderResult::plain("probe".into()))
        }
        fn start<'a>(&'a self, _ctx: &'a ToolContext) -> BoxFuture<'a, ()> {
            self.started.store(true, Ordering::SeqCst);
            Box::pin(std::future::ready(()))
        }
        fn permission_scopes(&self) -> BoxFuture<'_, Option<PermissionScopes>> {
            Box::pin(std::future::ready(Some(PermissionScopes::single(
                "probe".into(),
            ))))
        }
        fn execute<'a>(self: Box<Self>, _ctx: &'a ToolContext) -> ExecFuture<'a> {
            self.executed.store(true, Ordering::SeqCst);
            Box::pin(async {
                ToolExecResult::from(Ok::<_, String>(ToolOutput::Plain("ok".into())))
            })
        }
    }

    impl Tool for StartProbe {
        fn name(&self) -> &str {
            START_PROBE_NAME
        }
        fn description(&self, _ctx: &DescriptionContext) -> std::borrow::Cow<'_, str> {
            "start probe".into()
        }
        fn schema(&self) -> Value {
            serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false})
        }
        fn parse(&self, _input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
            Ok(Box::new(StartProbeInvocation {
                started: Arc::clone(&self.started),
                executed: Arc::clone(&self.executed),
            }))
        }
    }

    /// A denied tool should still get its preview, but never its `execute`.
    #[tokio::test]
    async fn start_runs_before_permission_denial_blocks_execute() {
        let mut ctx = denying_ctx(ToolKey::native(START_PROBE_NAME));
        let probe = StartProbe::default();
        let (started, executed) = (Arc::clone(&probe.started), Arc::clone(&probe.executed));
        ctx.registry = registered(Arc::new(probe));

        let done = dispatch(&ctx, START_PROBE_NAME, &serde_json::json!({})).await;

        assert!(done.is_error, "denial must error");
        assert!(
            started.load(Ordering::SeqCst),
            "start must run before permission enforcement"
        );
        assert!(
            !executed.load(Ordering::SeqCst),
            "execute must not run after denial"
        );
    }

    const PROBE_TOOL: &str = "probe";
    const PARALLEL_IDS: [&str; 2] = ["call_a", "call_b"];

    /// What one model call saw of its own context while it ran.
    struct CallView {
        id: String,
        cancel: CancelToken,
        scope: Arc<CallScope>,
        cancelled_while_running: bool,
    }

    fn probe_turn(ids: &[&str]) -> StreamResponse {
        StreamResponse {
            message: Message {
                role: Role::Assistant,
                content: ids
                    .iter()
                    .map(|id| ContentBlock::tool_use(*id, PROBE_TOOL, json!({ "id": id })))
                    .collect::<Vec<_>>()
                    .into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Runs one model turn of {ids} under {run}, with {on_call} inside each call.
    async fn run_turn(
        ids: &[&str],
        run: CancelToken,
        on_call: impl Fn(&ToolContext) + Send + Sync + 'static,
    ) -> Vec<CallView> {
        let (tx, _rx) = unbounded_channel::<Envelope>();
        let event_tx = EventSender::new(tx, 0);
        let mut ctx = stub_ctx_with(&AgentMode::Build, Some(&event_tx), None);
        ctx.cancel = run;
        let views = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&views);
        ctx.local_tools = Arc::new(HashMap::from([(
            PROBE_TOOL.to_owned(),
            local_tool(ToolAudience::all(), move |_input, call_ctx: ToolContext| {
                on_call(&call_ctx);
                record.lock().unwrap().push(CallView {
                    id: call_ctx.tool_use_id.clone().unwrap(),
                    cancel: call_ctx.cancel.clone(),
                    scope: call_ctx.call.clone().unwrap(),
                    cancelled_while_running: call_ctx.cancel.is_cancelled(),
                });
                Box::pin(async { Ok(String::new()) })
            }),
        )]));

        process_tool_calls(
            probe_turn(ids),
            &mut RecentCalls::new(),
            &mut History::new(Vec::new()),
            &ctx,
        )
        .await
        .unwrap();
        std::mem::take(&mut *views.lock().unwrap())
    }

    fn malformed_response() -> StreamResponse {
        StreamResponse {
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::invalid_tool_use(
                    "bad",
                    PROBE_TOOL,
                    PARSE_ERROR.to_owned(),
                )]
                .into(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn malformed_arguments_answer_with_an_error_and_never_run_the_tool() {
        let (tx, mut rx) = unbounded_channel::<Envelope>();
        let event_tx = EventSender::new(tx, 0);
        let mut ctx = stub_ctx_with(&AgentMode::Build, Some(&event_tx), None);
        let executed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&executed);
        ctx.local_tools = Arc::new(HashMap::from([(
            PROBE_TOOL.to_owned(),
            local_tool(ToolAudience::all(), move |_input, _ctx| {
                flag.store(true, Ordering::SeqCst);
                Box::pin(async { Ok(String::new()) })
            }),
        )]));

        process_tool_calls(
            malformed_response(),
            &mut RecentCalls::new(),
            &mut History::new(Vec::new()),
            &ctx,
        )
        .await
        .unwrap();

        assert!(!executed.load(Ordering::SeqCst), "the tool must not run");
        let done = iter::from_fn(|| rx.try_recv().ok())
            .find_map(|env| match env.event {
                AgentEvent::ToolDone(done) => Some(done),
                _ => None,
            })
            .expect("an error result");
        assert!(done.is_error);
        let text = done.output.as_text();
        assert!(text.starts_with(INVALID_ARGUMENTS_PREFIX), "got: {text}");
        assert!(text.contains(PARSE_ERROR), "got: {text}");
    }

    /// Malformed calls hash as `{}`, so an identical broken retry still counts
    /// toward the doom loop.
    #[tokio::test]
    async fn repeated_malformed_arguments_trip_the_doom_loop() {
        let (tx, mut rx) = unbounded_channel::<Envelope>();
        let event_tx = EventSender::new(tx, 0);
        let ctx = stub_ctx_with(&AgentMode::Build, Some(&event_tx), None);
        let mut recent_calls = RecentCalls::new();
        let mut history = History::new(Vec::new());

        for attempt in 1..=DOOM_LOOP_THRESHOLD {
            process_tool_calls(malformed_response(), &mut recent_calls, &mut history, &ctx)
                .await
                .unwrap();
            let text = iter::from_fn(|| rx.try_recv().ok())
                .find_map(|env| match env.event {
                    AgentEvent::ToolDone(done) => Some(done.output.as_text()),
                    _ => None,
                })
                .expect("a tool result");
            if attempt == DOOM_LOOP_THRESHOLD {
                assert_eq!(text, DOOM_LOOP_MESSAGE);
            } else {
                assert!(text.starts_with(INVALID_ARGUMENTS_PREFIX), "got: {text}");
            }
        }
    }

    #[tokio::test]
    async fn parallel_calls_each_get_their_own_scope_and_token_that_ends_with_the_call() {
        let (_run_trigger, run) = CancelToken::new();
        let views = run_turn(&PARALLEL_IDS, run.clone(), |_| {}).await;

        assert_eq!(views.len(), PARALLEL_IDS.len());
        for view in &views {
            assert_eq!(view.scope.id(), view.id);
            assert!(view.cancel.same_as(view.scope.cancel()));
            assert!(!view.cancelled_while_running);
            assert!(view.cancel.is_cancelled());
        }
        assert!(!Arc::ptr_eq(&views[0].scope, &views[1].scope));
        assert!(!run.is_cancelled(), "a call ending must not end the run");
    }

    /// Results keep the model's call order whatever order the calls finish
    /// in, and a panicking call still answers, so the turn can go on.
    #[tokio::test]
    async fn results_keep_call_order_and_a_panicking_call_still_answers() {
        const SLOW_ID: &str = "slow";
        const PANICKING_ID: &str = "boom";
        const FAST_ID: &str = "fast";
        const SLOW_DELAY: Duration = Duration::from_millis(50);
        const PANIC_MESSAGE: &str = "probe exploded";

        let (tx, _rx) = unbounded_channel::<Envelope>();
        let event_tx = EventSender::new(tx, 0);
        let mut ctx = stub_ctx_with(&AgentMode::Build, Some(&event_tx), None);
        ctx.local_tools = Arc::new(HashMap::from([(
            PROBE_TOOL.to_owned(),
            local_tool(ToolAudience::all(), |input, _ctx| {
                Box::pin(async move {
                    match input["id"].as_str() {
                        Some(SLOW_ID) => {
                            tokio::time::sleep(SLOW_DELAY).await;
                            Ok(SLOW_ID.to_owned())
                        }
                        Some(PANICKING_ID) => panic!("{PANIC_MESSAGE}"),
                        _ => Ok(FAST_ID.to_owned()),
                    }
                })
            }),
        )]));
        let mut history = History::new(Vec::new());

        process_tool_calls(
            probe_turn(&[SLOW_ID, PANICKING_ID, FAST_ID]),
            &mut RecentCalls::new(),
            &mut history,
            &ctx,
        )
        .await
        .unwrap();

        let results = history.as_slice().last().unwrap();
        let answers: Vec<(&str, bool, &str)> = results
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } => (tool_use_id.as_str(), *is_error, content.as_str()),
                other => panic!("not a tool result: {other:?}"),
            })
            .collect();
        assert_eq!(
            answers
                .iter()
                .map(|(id, is_error, _)| (*id, *is_error))
                .collect::<Vec<_>>(),
            [(SLOW_ID, false), (PANICKING_ID, true), (FAST_ID, false)]
        );
        assert!(answers[1].2.contains(PANIC_MESSAGE), "{}", answers[1].2);
    }

    #[tokio::test]
    async fn cancelling_the_run_cancels_an_unmoved_call() {
        let (run_trigger, run) = CancelToken::new();
        let run_trigger = Mutex::new(Some(run_trigger));
        let views = run_turn(&PARALLEL_IDS[..1], run, move |_| {
            if let Some(trigger) = run_trigger.lock().unwrap().take() {
                trigger.cancel();
            }
        })
        .await;

        assert!(views[0].cancelled_while_running);
    }
}

#[cfg(test)]
mod telemetry_tests {
    use test_case::test_case;

    use super::*;

    const BEFORE: &str = "a\nb\nc\n";
    const AFTER: &str = "a\nB\nc\nd\n";
    /// Under `DIFF_TIMEOUT` a stalled CI runner gets the coarser counts.
    const NO_TIMEOUT: Duration = Duration::MAX;

    #[test_case("operation was cancelled", ERROR_CANCELLED; "cancelled")]
    #[test_case("command timed out after 120s", ERROR_TIMEOUT; "timed_out")]
    #[test_case("permission denied: bash", ERROR_DENIED; "denied")]
    #[test_case("no such file or directory", ERROR_NOT_FOUND; "missing_file")]
    #[test_case("invalid input: expected a string", ERROR_INVALID_INPUT; "invalid")]
    #[test_case("boom", ERROR_OTHER; "fallback")]
    fn errors_bucket_into_low_cardinality_types(text: &str, expected: &str) {
        assert_eq!(classify_error(text), expected);
    }

    #[test]
    fn diffs_count_added_and_removed_lines() {
        assert_eq!(changed_lines(BEFORE, AFTER, NO_TIMEOUT), (2, 1));
        assert_eq!(changed_lines(BEFORE, BEFORE, NO_TIMEOUT), (0, 0));
    }
}

#[cfg(test)]
mod layer_mark_tests {
    use std::iter;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;
    use crate::tools::test_support::stub_ctx_with;
    use crate::{AgentMode, EventSender};

    const PLUGIN: &str = "guard";
    const ROW_ID: &str = "t1";

    /// A nested call has no row, so its mark must go up the caller's stream
    /// and never to a row by id.
    #[test_case(Some(ROW_ID), &[ROW_ID], &[] ; "own_row")]
    #[test_case(None, &[], &[PLUGIN] ; "callers_stream")]
    fn a_plugin_allowed_call_is_marked_on_the_closest_row(
        row: Option<&str>,
        marked_rows: &[&str],
        streamed: &[&str],
    ) {
        let (event_tx, mut events) = unbounded_channel();
        let mut ctx = stub_ctx_with(&AgentMode::Build, Some(&EventSender::new(event_tx, 0)), row);
        let (sink, mut live) = unbounded_channel();
        ctx.live_sink = Some(sink);

        mark_allowed_by(&ctx, Arc::from(PLUGIN));

        let rows: Vec<String> = iter::from_fn(|| events.try_recv().ok())
            .filter_map(|envelope| match envelope.event {
                AgentEvent::AllowedByPlugin { id, plugin } if plugin == PLUGIN => Some(id),
                _ => None,
            })
            .collect();
        let sent: Vec<String> = iter::from_fn(|| live.try_recv().ok())
            .filter_map(|ev| match ev {
                ToolLive::AllowedBy(plugin) => Some(plugin.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(rows, marked_rows);
        assert_eq!(sent, streamed);
    }
}
