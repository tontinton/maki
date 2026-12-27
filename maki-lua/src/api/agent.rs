//! `maki.agent` exposes subagent primitives to Lua plugins. Policy (retries,
//! validation, concurrency) lives in the task plugin, not here.

use std::collections::{HashMap, HashSet};
use std::future::ready;
use std::pin::pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use maki_agent::agent::{LoadedInstructions, base_tools, live_snapshot, told_mode, tool_dispatch};
use maki_agent::cancel::{CancelMap, CancelSlot, CancelToken};
use maki_agent::permissions::{PermissionAnswer, TaggedAnswer};
use maki_agent::tools::interpreter_bridge;
use maki_agent::tools::registry::ToolRegistry;
use maki_agent::tools::schema::sanitize_tool_input_schema;
use maki_agent::tools::{
    Authority, BackgroundFor, CallOrigin, Deadline, DescriptionContext, LocalTool, LocalTools,
    RequestTools, ToolAudience, ToolContext, ToolFilter, ToolLive, ToolOutputMode,
};
use maki_agent::types::ALLOWED_BY;
use maki_agent::{
    Activity, Agent, AgentEvent, AgentInput, AgentMode, AgentParams, AgentRunParams, AgentSeed,
    CallScope, Delivery, DoneReason, EMPTY_RESPONSE_MARKER, EndReason, Envelope, EventSender,
    EventStreamGuard, History, HistorySnapshot, InputSource, McpHandle, McpSession, RunContext,
    RunContextBuilder, RunLedger, RunTotals, SessionControl, SessionEvents, SessionMailbox,
    SessionStub, SubagentInfo, TaskHome, ToolDoneEvent, TurnHost, UNAVAILABLE_RESULT,
    asks_to_go_on, event_stream, run_turns,
};
use maki_lua_macro::{lua_class, lua_fn, lua_table};
use maki_providers::model::ModelTier;
use maki_providers::model_registry;
use maki_providers::provider;
use maki_providers::{
    AgentError, ContentBlock, ContextGauge, Message, Model, RequestOptions, Role, ThinkingConfig,
    add_cost,
};
use maki_storage::frame::StoredFrame;
use maki_storage::id::MakiId;
use maki_storage::now_epoch;
use maki_storage::sessions::StoredThinking;
use mlua::{
    Either as LuaEither, Function, IntoLua, IntoLuaMulti, Lua, LuaSerdeExt, Result as LuaResult,
    Table, UserData, UserDataRef, Value as LuaValue,
};
use serde::Serialize;
use serde_json::Value as JsonValue;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::{JoinHandle, spawn_blocking};
use tracing::info;

use crate::api::card::{Card, Painter, SessionActivity, View, owed_paints};
use crate::api::checkpoint_file::{self, CheckpointFile};
use crate::api::fs::make_absolute;
use crate::api::model::stale_tier_err;
use crate::api::session::{not_live, required_session};
use crate::api::tool::{audiences_to_lua, format_name, manifest_keys, parse_audience};
use crate::api::ui::buf::{BufHandle, default_click};
use crate::api::util::convert::{TableExt, json_to_lua, lua_to_json, lua_tool_result};
use crate::api::util::ctx::{AgentContext, LuaCtx};
use crate::api::util::pair::{Pair, err_pair, pair, try_pair};
use crate::background::{BackgroundInfo, BackgroundTask, BackgroundTasks, Fire, Kind};
use crate::plugin_permissions::{Permission, PluginPermissions, require};
use crate::runtime::{CANCELLED_MSG, active_task_cancel, host_ui};

const INTERRUPT_OPT: &str = "interrupt";
const ON_EVENT_OPT: &str = "on_event";
const DEFAULT_SESSION_AUDIENCE: ToolAudience = ToolAudience::GENERAL_SUB;
const OUTPUT_MODE_ERR: &str = "output_mode must be 'full' or 'compact'";
const OPTS_REQUIRED_ERR: &str = "opts table is required";
const WORKING_STATUS: &str = "working";
const IDLE_STATUS: &str = "idle";
const TASK_SCOPE: &str = "task";
const SESSION_SCOPE: &str = "session";
const NO_REGISTRY_ERR: &str = "tool registry not available";
const TOOLS_ARRAY_ERR: &str = "tools must be an array";
const FORK_CONFLICT_ERR: &str =
    "fork cannot be combined with checkpoint, tools or system: the chat brings its own";
const FORK_EMPTY_ERR: &str = "the session to fork has no messages yet";
const FORK_NO_PROMPT_ERR: &str =
    "the session to fork has no system prompt until its first request, send it a message first";
const ONLY_WITHOUT_FORK_ERR: &str =
    "only needs fork: without it, narrow tools with maki.agent.tools";
pub const UNPAID_REACH_ERR: &str = "this plugin does not hold what these tools reach";
pub const UNDECLARED_REACH: &str = "declare no permission and need";
const MCP_ENTRY: &str = "mcp = true";
pub const MCP_HINT: &str = "pass mcp = false";
const GRANT_HINT: &str = "or grant the permissions in plugin.toml";
const TASK_REQUIRED_ERR: &str = "maki.agent.session({ session = id }) and its prompts must run \
     in a task: maki.async.spawn, an autocmd callback or a tool handler";

/// Also returns the tier when the user's assignment picked the model. A curated
/// default that does not resolve falls back quietly. An assigned model is an
/// error instead, because running some other model would hide the stale
/// assignment from the user. Headless loads the models.dev catalog only for
/// the main model, so a catalog provider's spec has to warm it here first.
async fn resolve_model_from_ctx(
    ctx: &AgentContext,
    tier: Option<&str>,
) -> Result<(Model, Option<ModelTier>), String> {
    let Some(tier_str) = tier else {
        return Ok((Model::clone(&ctx.model), None));
    };
    let requested = tier_str.parse::<ModelTier>().map_err(|e| e.to_string())?;
    let effective = requested.capped_at(ctx.model.tier);
    if effective == ctx.model.tier {
        return Ok((Model::clone(&ctx.model), None));
    }
    let slug = &ctx.model.provider;
    if let Some(spec) = model_registry::resolve_tier(Some(slug), effective)
        .filter(|spec| ctx.model_policy.allows(spec))
    {
        let assigned = model_registry::override_tiers(&spec).contains(&effective);
        match Model::from_spec_or_warm_catalog(&spec).await {
            Ok(model) => return Ok((model, assigned.then_some(effective))),
            Err(e) if assigned => return Err(stale_tier_err(effective, &spec, e)),
            Err(_) => {}
        }
    }
    Model::from_tier_with_policy(slug, effective, &ctx.model_policy)
        .map(|model| (model, None))
        .map_err(|e| e.to_string())
}

fn model_to_lua_table(lua: &Lua, model: &Model) -> LuaResult<Table> {
    let tbl = lua.create_table()?;
    tbl.set("id", model.id.clone())?;
    tbl.set("tier", model.tier.to_string())?;
    tbl.set("provider", model.provider.to_string())?;
    tbl.set("spec", model.spec())?;
    Ok(tbl)
}

fn dispatch_ctx<'a>(ctx: &'a LuaCtx, method: &str) -> Result<&'a AgentContext, String> {
    ctx.agent()
        .ok_or_else(|| ctx.cap_err(&format!("maki.agent.{method}")))
}

/// What the config and the model take away from `base`, the same for a
/// subagent's tools as for the hints in its prompt.
fn config_filter(base: ToolFilter, agent: &AgentContext, model: &Model) -> ToolFilter {
    let disabled: Vec<&str> = agent
        .config
        .disabled_tools
        .iter()
        .map(String::as_str)
        .collect();
    base.excluding(&disabled)
        .excluding(maki_agent::tools::capability_exclusions(model))
}

fn required_opts(opts: Option<Table>) -> LuaResult<Table> {
    opts.ok_or_else(|| mlua::Error::runtime(OPTS_REQUIRED_ERR))
}

/// Settings left out come from the parent, and a thinking level the plugin
/// asks for can't go above the parent's. We clamp to the model once, right
/// here, so the status badge, `AgentInput` and the request all agree on what
/// this session really runs.
///
/// A level the plugin left out starts from what `provider.models` pins for this
/// model instead of the parent's, so a child on a cheaper model is not stuck at
/// the level the parent runs. The parent is still the ceiling.
///
/// A child on the parent's own model inherits instead, since the level there may
/// be a `/thinking` the user ran rather than the entry for the model.
fn session_opts(
    thinking: Option<ThinkingConfig>,
    fast: Option<bool>,
    parent: RequestOptions,
    parent_spec: &str,
    model: &Model,
) -> RequestOptions {
    let asked = thinking.or_else(|| {
        if model.spec() == parent_spec {
            return None;
        }
        maki_config::model_thinking_default(&model.spec()).map(ThinkingConfig::from)
    });
    RequestOptions {
        thinking: asked.map_or(parent.thinking, |t| t.clamp_to(parent.thinking)),
        fast: fast.unwrap_or(parent.fast),
        ..parent
    }
    .clamped(model)
}

/// The ctx-less form borrows a live chat session's settings by id. We copy
/// what we need and let the seed go, because holding it would keep an ended
/// chat session looking live.
fn seed_ctx(
    opts: &Table,
    cancel: CancelToken,
) -> LuaResult<Result<(MakiId, AgentContext), String>> {
    Ok(required_session(Some(opts))?.and_then(|session| {
        let seed = AgentSeed::live(session).ok_or_else(|| not_live(session))?;
        Ok((session, AgentContext::from(&seed.tool_context(cancel))))
    }))
}

/// Works on any live chat that said something. Whether a request already went
/// out only decides what the fork costs.
fn fork_origin(id: &str) -> Result<Arc<HistorySnapshot>, String> {
    let id = id.parse::<MakiId>().map_err(|e| e.to_string())?;
    let origin = live_snapshot(id).ok_or_else(|| not_live(id))?;
    if origin.messages.is_empty() {
        return Err(FORK_EMPTY_ERR.to_owned());
    }
    // An imported chat before its first run. Anthropic answers an empty
    // system with a 400.
    if origin
        .frame
        .as_deref()
        .and_then(StoredFrame::prefix)
        .is_none()
    {
        return Err(FORK_NO_PROMPT_ERR.to_owned());
    }
    Ok(origin)
}

/// Whether a fork may run a tool its origin lists. The origin's array was
/// built for the main audience, and dispatch does not check audiences.
fn fork_may_run(name: &str, audience: ToolAudience, only: Option<&[String]>) -> bool {
    only.is_none_or(|only| only.iter().any(|allowed| allowed == name))
        && ToolRegistry::global()
            .get(name)
            .is_some_and(|entry| entry.tool.audience().contains(audience))
}

/// Base definitions only: the session injects MCP definitions per request,
/// so baking them into a tools array would freeze the catalog. A session
/// opened from Lua is a subagent's, and a subagent never moves a call itself,
/// so it is not offered what only that needs.
fn base_definitions(
    agent: &AgentContext,
    model: &Model,
    base: ToolFilter,
    audience: ToolAudience,
    workflow: bool,
    mcp: bool,
) -> JsonValue {
    let ctx = DescriptionContext {
        filter: &config_filter(base, agent, model),
        audience,
        workflow,
        mcp: mcp && agent.mcp.is_some(),
    };
    ToolRegistry::global().definitions_with_background(
        &maki_agent::template::env_vars(),
        &ctx,
        model.supports_tool_examples(),
        false,
    )
}

/// A plugin denied `run` could hand `bash` to a model and let YOLO or an allow
/// rule run it, and in a session of the plugin's own nobody answers a prompt
/// at all. So a session pays for each tool the [`Authority`] a hook on it
/// pays, minus the content price: a declared capability costs itself, a tool
/// declaring `{}` is free, undeclared reach costs everything. A name the
/// registry does not know never dispatches, so it is free. The error names
/// every unpaid tool at once, so the author fixes them in one edit.
fn delegated_reach(
    lua: &Lua,
    perms: &PluginPermissions,
    tools: &[&str],
    mcp: bool,
    fork: bool,
) -> Result<(), String> {
    let registry = lua
        .app_data_ref::<Arc<ToolRegistry>>()
        .ok_or(NO_REGISTRY_ERR)?;
    let unpaid = |authority: Authority| -> Vec<Permission> {
        perms
            .lacking()
            .filter(|&perm| authority.requires(perm))
            .collect()
    };
    let undeclared_unpaid = unpaid(Authority::Unbounded);
    let mcp_unpaid = mcp && !undeclared_unpaid.is_empty();
    let mut clauses = Vec::new();
    let mut undeclared = Vec::new();
    let mut excepted = Vec::new();
    let mut seen = HashSet::new();
    if mcp_unpaid {
        undeclared.push(MCP_ENTRY);
    }
    for &name in tools {
        if !seen.insert(name) {
            continue;
        }
        let Some(registered) = registry.get(name) else {
            continue;
        };
        let authority = Authority::from(registered.tool.reach());
        let missing = unpaid(authority);
        if missing.is_empty() {
            continue;
        }
        excepted.push(format!("\"{name}\""));
        match authority {
            Authority::Unbounded => undeclared.push(name),
            _ => clauses.push(format!("{name} ({})", manifest_keys(&missing))),
        }
    }
    if !undeclared.is_empty() {
        clauses.push(format!(
            "{} {UNDECLARED_REACH} {}",
            undeclared.join(", "),
            manifest_keys(&undeclared_unpaid)
        ));
    }
    if clauses.is_empty() {
        return Ok(());
    }
    let mut fixes = Vec::new();
    if !excepted.is_empty() {
        let names = excepted.join(", ");
        fixes.push(if fork {
            format!("narrow the fork with only, leaving out {names}")
        } else {
            format!("leave them out of tools with except = {{ {names} }} in maki.agent.tools")
        });
    }
    if mcp_unpaid {
        fixes.push(MCP_HINT.to_owned());
    }
    Err(format!(
        "{UNPAID_REACH_ERR}: {}. To fix, {}, {GRANT_HINT}",
        clauses.join("; "),
        fixes.join(", ")
    ))
}

/// Task scope remembers the opening task so its end can retire the entry.
/// Session scope forgets it: only the chat or the plugin ends that one.
fn parse_scope(scope: Option<String>, task: u64) -> LuaResult<Option<u64>> {
    match scope.as_deref() {
        None | Some(TASK_SCOPE) => Ok(Some(task)),
        Some(SESSION_SCOPE) => Ok(None),
        Some(other) => Err(mlua::Error::runtime(format!(
            "maki.agent.session: unknown scope {other:?}; expected {TASK_SCOPE:?} or {SESSION_SCOPE:?}"
        ))),
    }
}

/// Where a session's events go. A session opened on a tool ctx reports to the
/// tool's parent agent, until the call that opened it moves to the background:
/// from then on it is a task of the chat. One a plugin opened by chat session
/// id is one from the start. Both report to `host`, the stream of the chat, as
/// a foreground session does, so every host (TUI, ACP, SDK, `-p`, daemon)
/// folds them in order and raises their asks.
#[derive(Clone)]
enum Upstream {
    Parent {
        tx: EventSender,
        adoption: Option<Adoption>,
    },
    Chat {
        host: Option<EventSender>,
        /// A UI shows the chat, so a user can retry a lapsed login.
        watched: bool,
        registry: BackgroundTasks,
        id: String,
    },
}

/// A ctx session under a model call: what it needs once that call moves.
#[derive(Clone)]
struct Adoption {
    call: Arc<CallScope>,
    /// See [`Upstream::Chat`].
    watched: bool,
    registry: BackgroundTasks,
    /// The session's `ui_id`.
    id: String,
}

impl Adoption {
    /// A session that closed has nothing left to stop. A top-level `task`
    /// shares its id with the call, whose entry is not ours to retire.
    fn release(&self, control: &Arc<SessionControl>) {
        self.call.remove_session(control);
        if self.call.home().is_some() && self.call.id() != self.id {
            self.registry.remove(&self.id);
        }
    }
}

/// Gives a session opened under a moved call an entry of its own, so its
/// adopted tab can be stopped by its id. It reports where the call does, so
/// the call's caller reaches it, by its own id or by the call's. A top-level
/// `task` shares the call's id, so the call's entry takes its control
/// instead. An entry its chat refuses fires the session as it drops, and its
/// chat ending ends the session anyway.
pub(crate) fn adopt_session(registry: &BackgroundTasks, home: &TaskHome, stub: SessionStub) {
    if stub.ui_id == home.id {
        registry.update(&home.id, |entry| entry.attach(stub.control));
        return;
    }
    let entry = BackgroundTask {
        info: BackgroundInfo {
            id: stub.ui_id,
            plugin: stub.plugin,
            name: stub.name,
            kind: Kind::Nested {
                parent: home.id.clone(),
            },
            started_at: now_epoch(),
            cost: None,
        },
        session: home.chat,
        task: None,
        cancel: Fire::Handle(stub.control.handle()),
        stopped: None,
        control: Some(stub.control),
        replied: false,
        mailbox: registry.mailbox(&home.id),
        events: None,
    };
    if let Err(error) = registry.register(entry) {
        tracing::debug!(call = %home.id, %error, "session under a moved call outlived its chat");
    }
}

impl Upstream {
    /// Everything goes up under the run its reader routes it by: the one the
    /// session's call belongs to.
    fn send(&self, event: AgentEvent, subagent: Option<SubagentInfo>) {
        let tx = match self {
            Self::Parent { tx, .. } => Some(tx),
            Self::Chat { host, .. } => host
                .as_ref()
                .filter(|_| names_its_session(&event, subagent.as_ref())),
        };
        if let Some(tx) = tx {
            let _ = tx.send_envelope(Envelope {
                event,
                subagent,
                run_id: tx.run_id(),
            });
        }
    }

    /// Nobody can answer an ask sent here: no stream that carries it to a
    /// host, no channel the answer comes back on, or for a lapsed login, which
    /// the host raises no ask for, no UI that retries it.
    fn unattended(&self, event: &AgentEvent, info: Option<&SubagentInfo>) -> bool {
        let Self::Chat { host, watched, .. } = self else {
            return false;
        };
        host.is_none()
            || match event {
                AgentEvent::PermissionRequest { .. } => {
                    info.is_none_or(|info| info.answer_tx.is_none())
                }
                _ => !watched,
            }
    }

    /// The chat a ctx session's call moved to, once it has. `None` before the
    /// move and for a session that already reports to a chat.
    fn adopted(&self) -> Option<Self> {
        let Self::Parent {
            tx,
            adoption: Some(adoption),
        } = self
        else {
            return None;
        };
        adoption.call.home()?;
        Some(Self::Chat {
            host: Some(tx.clone()),
            watched: adoption.watched,
            registry: adoption.registry.clone(),
            id: adoption.id.clone(),
        })
    }

    fn follow_move(&mut self) {
        if let Some(adopted) = self.adopted() {
            *self = adopted;
        }
    }

    /// A plugin task shows up in its chat as soon as it opens, so the user can
    /// find it in `/tasks` and stop it even before its first prompt.
    fn open_task(&self, info: SubagentInfo) {
        self.send(AgentEvent::SubagentOpened, Some(info));
    }

    /// The transcript as of now. A plugin task writes it after every prompt,
    /// so a monitor that dies with the process still leaves what it did.
    fn send_history(&self, tool_use_id: &str, messages: Vec<Message>) {
        self.send(
            AgentEvent::SubagentHistory {
                tool_use_id: tool_use_id.to_owned(),
                messages,
            },
            None,
        );
    }
}

/// On the stream of a chat an unstamped event is the chat's own, and an
/// unstamped close even ends the stream. A transcript names its session itself.
fn names_its_session(event: &AgentEvent, stamp: Option<&SubagentInfo>) -> bool {
    stamp.is_some() || matches!(event, AgentEvent::SubagentHistory { .. })
}

/// Whether `event` ends at this relay. A nested session's ends would end the
/// session above it, whose stamp they would carry. A failed run ends with its
/// own error, or its host would tell it as cancelled. A cut one on a call ends
/// with the `StreamClosed`, which tells just that.
fn stays_here(event: &AgentEvent, handed_up: bool, to_chat: bool) -> bool {
    match event {
        AgentEvent::Error { message, .. } => handed_up || (!to_chat && *message == CANCELLED_MSG),
        AgentEvent::Done { .. } | AgentEvent::StreamClosed => handed_up,
        AgentEvent::ToolOutput { .. }
        | AgentEvent::ToolPending { .. }
        | AgentEvent::SubagentHistory { .. } => true,
        _ => false,
    }
}

#[derive(Clone, Default, Serialize)]
pub(super) struct SessionStats {
    pub(super) turns: usize,
    pub(super) tool_calls: usize,
    pub(super) failed_tool_calls: usize,
}

impl SessionStats {
    pub(super) fn tool_done(&mut self, is_error: bool) {
        self.tool_calls += 1;
        self.failed_tool_calls += usize::from(is_error);
    }

    fn observe(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::TurnComplete(_) => self.turns += 1,
            AgentEvent::ToolDone(done) => self.tool_done(done.is_error),
            _ => {}
        }
    }
}

struct PromptFeed {
    first_run: u64,
    view: bool,
    observe: bool,
    tx: UnboundedSender<SessionActivity>,
}

impl PromptFeed {
    fn send(&self, envelope: &Envelope) {
        if envelope.run_id < self.first_run || self.tx.is_closed() {
            return;
        }
        if self.observe
            && let Some(event) = Progress::of(&envelope.event)
        {
            let _ = self.tx.send(SessionActivity::Progress(event));
        }
        if self.view
            && let Some(activity) = SessionActivity::of(&envelope.event)
        {
            let _ = self.tx.send(activity);
        }
    }
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Progress {
    ToolStart {
        tool_id: String,
        tool: Arc<str>,
    },
    ToolDone {
        tool_id: String,
        tool: Arc<str>,
        is_error: bool,
    },
    TurnComplete {
        input_tokens: u64,
        output_tokens: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        context_size: Option<u32>,
        context_window: u32,
    },
    Retry {
        attempt: u32,
    },
}

impl Progress {
    fn of(event: &AgentEvent) -> Option<Self> {
        Some(match event {
            AgentEvent::ToolStart(start) => Self::ToolStart {
                tool_id: start.id.clone(),
                tool: Arc::clone(&start.tool),
            },
            AgentEvent::ToolDone(done) => Self::ToolDone {
                tool_id: done.id.clone(),
                tool: Arc::clone(&done.tool),
                is_error: done.is_error,
            },
            AgentEvent::TurnComplete(turn) => Self::TurnComplete {
                input_tokens: turn.usage.total_input(),
                output_tokens: turn.usage.output,
                context_size: turn.context_size,
                context_window: turn.context_window,
            },
            AgentEvent::Retry { attempt, .. } => Self::Retry { attempt: *attempt },
            _ => return None,
        })
    }
}

impl IntoLua for Progress {
    fn into_lua(self, lua: &Lua) -> LuaResult<LuaValue> {
        lua.to_value(&self)
    }
}

/// Forwards subagent events upstream, stamped with the subagent identity.
/// Usage goes live on the tool header while the run goes on (last turn's tokens
/// plus the run's summed cost). `done_tx` tells `prompt` when the relay has seen
/// the end of its last run. Upstream hears `Done` stamped, so a host ends the
/// subagent's own run with its real outcome and bill, never the root's. It hears
/// `Error` the same way, or a host would tell a failed run as cancelled. What
/// stays here is in [`stays_here`], the ends of a nested session among it: its
/// events go up under this session's stamp, which is still open. Upstream hears
/// `StreamClosed`, stamped, once the session is gone. The registry adds up every
/// turn it sees, compactions and nested subagents too, each under the model that
/// ran it. Nested relays hand their turns up here instead of billing them, and
/// `Done` only repeats the run's total, so no turn gets paid twice.
///
/// A ctx session switches to the chat between two events once its call moved,
/// so none is reordered. The parent's run is still live at the switch, so the
/// events it already got are not stale yet. Headless, an ask sent there is
/// answered as unattended instead of parking the session for good, unless the
/// chat's stream can carry the answer back (see `Upstream::unattended`).
///
/// `feed` gets what this session did itself, never what a nested subagent
/// handed up, so a card counts only its own session's calls and turns.
///
/// A nested session whose own call moved still reports through here, so it
/// goes up under this session's stamp as it did before the move.
///
/// The session's own turns and tool results are its cue to save. The agent
/// sends both just before it appends them, so a save may miss the newest
/// round, but the next request's turn always finds it in place: a round is
/// on disk once the model answers the request it went out with.
async fn relay_session_events(
    mut sub_events: SessionEvents,
    mut upstream: Upstream,
    subagent_info: Arc<OnceLock<SubagentInfo>>,
    done_tx: watch::Sender<(u64, SessionStats)>,
    live_sink: Option<UnboundedSender<ToolLive>>,
    feed: Option<watch::Receiver<Option<PromptFeed>>>,
    checkpoints: Arc<CheckpointFile>,
) {
    let mut cost = None;
    let mut stats = SessionStats::default();
    while let Some(envelope) = sub_events.next().await {
        upstream.follow_move();
        if upstream.unattended(&envelope.event, subagent_info.get())
            && let Some(answer) = unattended_answer(&envelope.event)
        {
            if let Some(answers) = subagent_info.get().and_then(|i| i.answer_tx.as_ref()) {
                let _ = answers.send(answer);
            }
            continue;
        }
        let handed_up = envelope.subagent.is_some();
        if !handed_up {
            stats.observe(&envelope.event);
            if let Some(subscription) = &feed
                && let Some(feed) = &*subscription.borrow()
            {
                feed.send(&envelope);
            }
        }
        match &envelope.event {
            AgentEvent::TurnComplete(turn) => {
                if !handed_up {
                    checkpoints.nudge();
                }
                add_cost(&mut cost, turn.cost);
                if let Some(sink) = &live_sink {
                    let _ = sink.send(ToolLive::Usage(turn.usage.format_total_cost(cost)));
                }
                // Updated before the tab hears of the turn, so whoever sees
                // the bill in the chat also sees it in `maki.agent.list()`.
                // A moved top-level `task` shares its id with the call, so
                // this bills the call's own entry.
                if let Upstream::Chat { registry, id, .. } = &upstream {
                    registry.update(id, |e| e.info.cost = cost);
                }
            }
            AgentEvent::ToolResultsSubmitted { .. } if !handed_up => checkpoints.nudge(),
            AgentEvent::Done { .. } | AgentEvent::Error { .. } if !handed_up => {
                done_tx.send_replace((envelope.run_id, stats.clone()));
            }
            _ => {}
        }
        let to_chat = matches!(upstream, Upstream::Chat { .. });
        if stays_here(&envelope.event, handed_up, to_chat) {
            continue;
        }
        upstream.send(envelope.event, subagent_info.get().cloned());
    }
    upstream.follow_move();
    // Last, so a host reading the parent's stream sees the end after every
    // event of the session. Unstamped, it would end the parent's stream.
    let info = subagent_info.get().cloned();
    if info.is_some() || matches!(upstream, Upstream::Chat { .. }) {
        upstream.send(AgentEvent::StreamClosed, info);
    }
}

/// The answer to an ask that parks the run until the user replies, given in
/// place of a user nobody can reach. A permission is refused as unattended.
/// An auth retry rereads the credentials, and fails the run once the agent's
/// own retry budget is spent.
fn unattended_answer(event: &AgentEvent) -> Option<String> {
    match event {
        AgentEvent::PermissionRequest { id, .. } => {
            Some(TaggedAnswer::new(id, PermissionAnswer::Unattended).encode())
        }
        AgentEvent::AuthRequired => Some(String::new()),
        _ => None,
    }
}

/// Look up the model that the current agent is using, or pick a cheaper one.
/// You might want a cheaper model for simple subtasks (summaries, classification)
/// without hard-coding a model name.
///
/// The returned table has fields: `id` (string), `tier` (string),
/// `provider` (string), `spec` (string), `assigned_tier` (string?).
/// `assigned_tier` is set when the user assigned this model to that tier, and
/// nil for an explicit `spec`, the inherited model or a curated default. Mention
/// it in your errors, since the user may have forgotten the assignment. If an
/// assigned model no longer resolves, you get an error instead of another model.
///
/// @param ctx LuaCtx Agent context.
/// @param opts table? Optional fields:
///   `tier` (string?) - target tier, e.g. `"fast"`, `"mid"`, `"best"`. Clamped to
///     the parent tier so you cannot escalate. Resolved by
///     `maki.model.tier`, so a `/model` pick for the tier wins over the
///     session provider's curated default.
///   `spec` (string?) - exact model spec string, e.g. `"claude-3-5-haiku-20241022"`.
///     Takes precedence over `tier`.
/// @return (table?, string?) Model table on success, or `(nil, err)` on failure.
/// @example
/// local model, err = maki.agent.resolve_model(ctx, { tier = "fast" })
/// if err then error(err) end
/// print(model.spec, model.tier)
#[lua_fn]
async fn resolve_model(
    lua: Lua,
    ctx: UserDataRef<LuaCtx>,
    opts: Option<Table>,
) -> LuaResult<Pair<Table>> {
    let agent = try_pair!(dispatch_ctx(&ctx, "resolve_model"));
    let tier_str = opts
        .as_ref()
        .and_then(|t| t.opt::<String>("tier").ok().flatten());
    let spec_str = opts
        .as_ref()
        .and_then(|t| t.opt::<String>("spec").ok().flatten());

    let (model, assigned_tier) = match spec_str {
        Some(ref spec) => (
            try_pair!(Model::from_spec_with_policy(spec, &agent.model_policy).await),
            None,
        ),
        None => try_pair!(resolve_model_from_ctx(agent, tier_str.as_deref()).await),
    };
    let tbl = model_to_lua_table(&lua, &model)?;
    tbl.set("assigned_tier", assigned_tier.map(|tier| tier.to_string()))?;
    Ok((Some(tbl), None))
}

/// Build a system prompt from the parent's resolved prompt catalogue.
/// Plugin template and section replacements apply. Environment variables like
/// `{cwd}` are substituted automatically. Use this when you need a ready-made
/// prompt for a subagent session.
///
/// @param ctx LuaCtx Agent context.
/// @param opts table Required fields:
///   `prompt_id` (string) - one of `"research"`, `"general"`, `"system"`.
/// Optional fields:
///   `instructions` (string|boolean?) - text inserted at the template's
///     `{{instructions}}` marker.
///     `true` loads project instruction files.
///     `false` or nil omits them.
///   `tools` (table[]?) - the definitions the session will get, as returned
///     by `maki.agent.tools`. A plugin's hints are dropped when none of its
///     tools are in it. Without it, the hints follow the config.
/// @return (string?, string?) The assembled prompt string, or `(nil, err)` on failure.
/// @example
/// local prompt, err = maki.agent.system_prompt(ctx, {
///   prompt_id = "research",
///   instructions = true,
///   tools = tool_defs,
/// })
/// if err then error(err) end
#[lua_fn]
async fn system_prompt(lua: Lua, ctx: UserDataRef<LuaCtx>, opts: Table) -> LuaResult<Pair<String>> {
    let agent = try_pair!(dispatch_ctx(&ctx, "system_prompt"));
    let slots = Arc::clone(&agent.prompt_slots);
    let instructions_config = agent.config.instructions.clone();
    let filter = match opts.opt::<LuaValue>("tools")? {
        Some(tools) => match lua_to_json(&lua, &tools)? {
            defs @ JsonValue::Array(_) => {
                Arc::clone(RequestTools::assembled(defs, &agent.config, &agent.model).filter())
            }
            _ => return Err(mlua::Error::runtime(TOOLS_ARRAY_ERR)),
        },
        None => Arc::new(config_filter(ToolFilter::All, agent, &agent.model)),
    };
    let prompt_id_str: String = opts.get("prompt_id")?;
    let prompt_id = match prompt_id_str.as_str() {
        "research" => maki_agent::prompt::PromptId::Research,
        "general" => maki_agent::prompt::PromptId::General,
        "system" => maki_agent::prompt::PromptId::System,
        other => return Ok(err_pair(format!("unknown prompt_id: {other}"))),
    };

    let vars = maki_agent::template::env_vars();
    let instructions_val: LuaValue = opts.get("instructions")?;
    let instructions = match instructions_val {
        LuaValue::Boolean(true) => {
            let cwd = vars.apply("{cwd}").into_owned();
            spawn_blocking(move || {
                maki_agent::agent::load_instruction_text(&cwd, &instructions_config)
            })
            .await
            .map_err(mlua::Error::external)?
        }
        LuaValue::Boolean(false) | LuaValue::Nil => String::new(),
        LuaValue::String(s) => s.to_str()?.to_owned(),
        _ => return Err(mlua::Error::runtime("instructions must be bool or string")),
    };

    let registry = try_pair!(
        lua.app_data_ref::<Arc<ToolRegistry>>()
            .map(|registry| Arc::clone(&registry))
            .ok_or(NO_REGISTRY_ERR)
    );
    let slots = slots.for_tools(&registry, &filter);
    Ok((Some(slots.render(prompt_id, &vars, &instructions)), None))
}

/// Get the list of tool definitions for a given audience. Pass the result
/// straight into `maki.agent.session()` or use it to inspect what tools are
/// available.
///
/// A session costs what its tools reach (see `maki.agent.session`). To keep
/// only tools the plugin can pay for, filter on each tool's `permission`
/// from `maki.api.get_tool`, as the example does.
///
/// Without a `ctx`, pass `session = id` in `opts` to get the tools a
/// background session of that chat would have.
///
/// @param ctx LuaCtx|table Agent context, or `opts` when called without one.
/// @param opts table? Required with a ctx. Fields:
///   `session` (string) - only without a ctx: id of a live chat session.
///   `audience` (string) - tool audience filter, e.g. `"general"`, `"subagent"`,
///     `"general_sub"`.
/// Optional fields:
///   `only` (string[]?) - include only these tool names.
///   `except` (string[]?) - exclude these tool names.
///   `workflow` (boolean?) - use workflow-mode descriptions. Default: `false`.
///   `spec` (string?) - evaluate capability exclusions against this model spec.
///   `mcp` (boolean?) - describe tools as if MCP is reachable. Default: `false`.
///     Match what you pass to `maki.agent.session()`, or the descriptions
///     advertise MCP tools the session cannot call.
/// @return (table?, string?) Array of tool definition tables, or `(nil, err)` on failure.
/// @example
/// local defs, err = maki.agent.tools(ctx, {
///   audience = "general_sub",
///   except = { "bash", "write" },
/// })
/// if err then error(err) end
/// print(#defs .. " tools available")
///
/// -- Keep only tools this plugin can hand to a session. `held` is the
/// -- set of permission keys the plugin was granted.
/// local held = { fs_read = true, net = true }
/// local affordable = {}
/// for _, def in ipairs(defs) do
///   local perms = maki.api.get_tool(def.name).permission
///   local ok = perms ~= nil
///   for _, p in ipairs(perms or {}) do
///     ok = ok and held[p] == true
///   end
///   if ok then table.insert(affordable, def) end
/// end
#[lua_fn]
async fn tools(
    lua: Lua,
    ctx: LuaEither<UserDataRef<LuaCtx>, Table>,
    opts: Option<Table>,
) -> LuaResult<Pair<LuaValue>> {
    let (agent, opts) = match ctx {
        LuaEither::Left(ctx) => (
            try_pair!(dispatch_ctx(&ctx, "tools")).clone(),
            required_opts(opts)?,
        ),
        LuaEither::Right(opts) => (try_pair!(seed_ctx(&opts, CancelToken::none())?).1, opts),
    };
    let audience_str: String = opts.get("audience")?;
    let audience = try_pair!(
        ToolAudience::parse_name(&audience_str)
            .ok_or_else(|| format!("unknown audience: {audience_str}"))
    );

    let only: Option<Vec<String>> = opts.opt("only")?;
    let except: Option<Vec<String>> = opts.opt("except")?;
    let workflow: bool = opts.opt::<bool>("workflow")?.unwrap_or(false);
    let spec_str: Option<String> = opts.opt("spec")?;
    let mcp_enabled: bool = opts.opt::<bool>("mcp")?.unwrap_or(false);

    let parsed = match spec_str {
        Some(spec) => Model::from_spec_with_policy(&spec, &agent.model_policy)
            .await
            .ok(),
        None => None,
    };
    let model = parsed.as_ref().unwrap_or(&agent.model);

    let base = match (only, except) {
        (Some(o), _) => ToolFilter::Only(o),
        (_, Some(e)) => ToolFilter::AllExcept(e),
        _ => ToolFilter::All,
    };
    let defs = base_definitions(&agent, model, base, audience, workflow, mcp_enabled);

    Ok((Some(json_to_lua(&lua, &defs)?), None))
}

/// Every tool name this context can dispatch: registry tools, MCP tools
/// (deferred ones included), host tools (ACP client tools, a subagent's
/// `structured_output`) and `tool_search`. Reach for it when you expose tools
/// inside a sandbox and need the names to bind. `maki.api.get_tools()` covers
/// the registry alone and has no view of the session.
///
/// The list already accounts for this session's audience, the config's
/// `disabled_tools` and the model's capabilities. Read `audiences` to layer
/// your own policy on top. A sandbox wants `interpreter`.
///
/// Each name shows up once, described by the tool a call would really reach, so
/// a host tool that shadows a registry name reports its own audience rather
/// than the shadowed one's.
///
/// @param ctx LuaCtx Agent context.
/// @return (table?, string?) Array of `{ name, alias?, source, audiences, schema? }`,
///   or `(nil, err)` on failure. `source` is one of `"native"`, `"local"`,
///   `"mcp"`. `alias` is a safe identifier to bind, set only when `name` is not
///   one (say `srv__get-docs`). Dispatch `name` in every case. `schema` comes
///   with registry tools only.
/// @example
/// local tools, err = maki.agent.callable_tools(ctx)
/// if err then error(err) end
/// for _, t in ipairs(tools) do
///   print(t.source, t.alias or t.name)
/// end
#[lua_fn]
async fn callable_tools(lua: Lua, ctx: UserDataRef<LuaCtx>) -> LuaResult<Pair<Table>> {
    let agent = try_pair!(dispatch_ctx(&ctx, "callable_tools"));
    let out = lua.create_table()?;
    for (i, tool) in tool_dispatch::callable(&agent.to_tool_context())
        .into_iter()
        .enumerate()
    {
        let t = lua.create_table()?;
        t.set("name", tool.name)?;
        if let Some(alias) = tool.alias {
            t.set("alias", alias)?;
        }
        t.set("source", tool.source)?;
        t.set("audiences", audiences_to_lua(&lua, tool.audience)?)?;
        if let Some(schema) = tool.schema {
            t.set("schema", json_to_lua(&lua, &schema)?)?;
        }
        out.set(i + 1, t)?;
    }
    Ok((Some(out), None))
}

/// Run a tool by name and wait for the result. This is how you call built-in
/// tools (like `read`, `bash`, `glob`) from Lua without going through the LLM.
///
/// Live events (streaming output, annotations, cumulative usage) are delivered
/// through optional callbacks while the tool runs.
///
/// @param ctx LuaCtx Agent context.
/// @param name string Tool name, e.g. `"bash"`, `"read"`.
/// @param input table|any Tool input (JSON-serializable). Must match the tool's `input_schema`.
/// @param opts table? Optional fields:
///   `timeout` (integer?) - deadline in seconds.
///   `output_mode` (string?) - "full" (default) returns the complete text.
///     "compact" returns what the model would get, with output limits and
///     RTK rewriting. Permissions and hooks apply in both modes, and hooks
///     see the mode as `ctx.output_mode`.
///   `on_live_buf` (function?) - called with a `BufHandle` for each live buffer
///     the tool publishes. Must not yield.
///   `on_annotation` (function?) - called with an annotation string for each
///     annotation event. Must not yield. A call a `permission.prompt` layer
///     allowed arrives as `"allowed by <plugin>"`. Without this callback that
///     mark goes on your own tool's row instead. A subagent running another
///     model than yours arrives as that model's spec.
///   `on_usage` (function?) - called with a subagent's running total cost
///     after each of its turns, like `"$0.072"`, or its token counts when the
///     model has no price. Must not yield.
///   `on_movable` (function?) - called with `true` when the child registers
///     `ctx:on_background`, so the caller knows it may outlive the turn, and
///     `false` if it loses that. Must not yield.
///   `on_task` (function?) - called with the task id when the child runs as
///     a subagent, which `/tasks` then lists as a task of its own. Must not
///     yield.
/// @return (string?, string?, string?) Tool output text and its format
///   (`"markdown"` or `"plain"`, as a tool handler sets it), or `(nil, err)`
///   on failure. Instruction files the child picks up (a subdirectory `AGENTS.md`) are
///   not in the text: they land on the calling tool's own result.
/// @example
/// local out, err = maki.agent.call_tool(ctx, "bash", {
///   command = "ls -la",
///   timeout = 10,
/// })
/// if err then error(err) end
/// print(out)
#[lua_fn]
async fn call_tool(
    lua: Lua,
    ctx: UserDataRef<LuaCtx>,
    name: String,
    input: LuaValue,
    opts: Option<Table>,
) -> LuaResult<(Option<String>, Option<String>, Option<&'static str>)> {
    let done = match dispatch_child(&lua, ctx, &name, &input, opts).await? {
        Ok(done) => done,
        Err(e) => return Ok((None, Some(e), None)),
    };
    Ok(match interpreter_bridge::flatten(&done) {
        Ok(text) => (
            Some(text),
            None,
            Some(format_name(done.output.is_markdown())),
        ),
        Err(e) => (None, Some(e), None),
    })
}

async fn dispatch_child(
    lua: &Lua,
    ctx: UserDataRef<LuaCtx>,
    name: &str,
    input: &LuaValue,
    opts: Option<Table>,
) -> LuaResult<Result<ToolDoneEvent, String>> {
    let input_json = lua_to_json(lua, input)?;
    let agent = match dispatch_ctx(&ctx, "call_tool") {
        Ok(agent) => agent,
        Err(e) => return Ok(Err(e.to_string())),
    };
    let mut tctx = agent.to_tool_context();
    tctx.output_mode = ToolOutputMode::Full;
    // Open even without callbacks: when a plugin answers the child's
    // permission prompt, the user still has to see it somewhere.
    let (live_tx, live_rx) = unbounded_channel();
    tctx.live_sink = Some(live_tx);
    let (mut on_buf, mut on_ann, mut on_usage, mut on_movable, mut on_task) =
        (None, None, None, None, None);
    if let Some(o) = opts {
        if let Some(mode) = o.opt::<String>("output_mode")? {
            let Some(mode) = ToolOutputMode::parse(&mode) else {
                return Ok(Err(OUTPUT_MODE_ERR.into()));
            };
            tctx.output_mode = mode;
        }
        if let Some(secs) = o.opt::<u64>("timeout")? {
            tctx.deadline = Deadline::after(Duration::from_secs(secs));
        }
        on_buf = o.opt::<Function>("on_live_buf")?;
        on_ann = o.opt::<Function>("on_annotation")?;
        on_usage = o.opt::<Function>("on_usage")?;
        on_movable = o.opt::<Function>("on_movable")?;
        on_task = o.opt::<Function>("on_task")?;
    }
    let cbs = LiveCallbacks {
        tool: name,
        caller: ToolContext::clone(agent),
        on_buf,
        on_ann,
        on_usage,
        on_movable,
        on_task,
    };
    drop(ctx);
    if let Err(e) = tctx.deadline.check() {
        return Ok(Err(e.to_string()));
    }
    let done = dispatch_racing_live(&tctx, name, &input_json, live_rx, &cbs).await;
    // Same fallback the UI applies on tool completion, so a batch child's
    // header carries the annotation its standalone run would get.
    let annotation = done
        .annotation
        .clone()
        .or_else(|| (!done.is_error).then(|| done.output.annotation()).flatten());
    if let Some(a) = annotation {
        cbs.deliver(ToolLive::Annotation(a)).await;
    }
    Ok(Ok(done))
}

/// Create a new subagent session. The session inherits the parent model and
/// MCP handle unless you override them. You get back a `Session` object that
/// you can send messages to with `:prompt()`.
///
/// This is the main way to spin up a sub-conversation with its own history
/// and tool set.
///
/// Without a `ctx`, `maki.agent.session({ session = id, ... })` opens a
/// background session. It borrows the model, permissions and MCP of the live
/// chat session `id` and is not tied to any turn. Call it and its `:prompt()`
/// from a task: a `maki.async.spawn` task, an autocmd callback or a tool
/// handler. This form needs the `agent` plugin permission.
///
/// Nobody can answer its permission prompts, so a call that would prompt is
/// denied and the subagent is told why. Your rules, "allow for this session"
/// answers and YOLO still apply, so add allow rules for what it runs (see
/// [Permissions](/docs/permissions/)). It always runs in build mode. While the
/// chat is in plan mode its file-write tools are denied. Its thinking never
/// goes above the chat's current setting.
///
/// With or without a ctx, the plugin must hold what its tools reach, because
/// YOLO, allow rules and background sessions skip the prompt. Each tool costs:
///
/// - A declared permission (`bash`: `run`, `read`: `fs_read`): that one.
/// - `permission = {}`, and `local_tools` (they run as the plugin): nothing.
/// - No declaration (`batch`, `code_execution`), or `mcp = true` on a chat
///   with MCP servers: every permission except `agent` and `input`.
///
/// Look a tool up with `maki.api.get_tool` or on the [Tools](/docs/tools/)
/// page. If the plugin cannot pay, the error names each tool it cannot pay
/// for and the `except` list that leaves them out. The bundled `task` plugin
/// hands over the whole chat, so it holds every permission.
///
/// `scope` sets the lifetime. `"task"`, the default, ends the session with
/// the task that opened it: an autocmd callback when it returns, a tool
/// handler with its tool call, a `maki.async.spawn` task when it finishes.
/// `"session"` outlives the task. Both end at `:close()`, when the chat
/// session ends (`/new`, closing the tab) and when the plugin unloads
/// (`/reload`). Turn ends, Esc and rewinds leave it alone. Esc on a tool
/// call still cancels a prompt that the tool's handler is waiting on.
///
/// A polling monitor opens one per round inside a `maki.async.spawn` loop.
/// An event-driven one opens once with `scope = "session"`, keeps the handle
/// and prompts it from autocmd callbacks.
///
/// Opened by chat session id, it shows up in that chat as a task owned by
/// the plugin as soon as it opens: a transcript tab, a `plugin` field in
/// `/tasks` and `maki.task.list()`, `"idle"` before and between prompts, and
/// its spend in the chat's totals after each turn. Esc in its tab or Ctrl+S in
/// `/tasks` closes it, and the pending `:prompt()` returns `"stopped by user"`
/// rather than `"cancelled"`, so a loop can tell the user's stop from its own
/// task ending and stop rather than reopen. Permission prompts stay denied even
/// though the task has a tab: a prompt in an unfocused tab would stall a
/// monitor silently, a denial reaches the plugin as an error it can handle.
/// Setting `plugins.<name>.enabled = false` stops a plugin's monitors from
/// the next `/reload`. Under `maki -p` and ACP there is no live chat
/// session, so opening one fails with "session not live". The
/// [maki.agent](#maki-agent) overview has a full monitor.
///
/// `fork` opens a side agent that already knows a live chat. It starts from
/// the chat's messages and system prompt, and sends the chat's own tool array
/// with them, so it reads the chat's prompt cache instead of paying for the
/// transcript again. The chat itself never changes.
/// A fork of a chat in plan mode is in plan mode too.
///
/// So a fork lists every tool of the chat, but it may run only those its
/// `audience` can use, narrowed by `only`, and MCP tools only with
/// `mcp = true`. Any other call is refused. Tell the fork in its prompt what
/// it may use, so it does not waste a turn on the rest. The plugin pays only
/// for what may run, so with `only = {}` the tools cost nothing.
///
/// A chat that sent nothing since it was resumed has no cache to share, and
/// `local_tools` or another `model_spec` miss it. The fork still works, but it
/// pays full price for the transcript and lists only what it may run.
/// Leave `thinking` out too: on Anthropic, a setting other than the chat's
/// drops the cached messages.
///
/// @param ctx LuaCtx|table Agent context, or `opts` when called without one.
/// @param opts table? Required with a ctx. Optional fields:
///   `session` (string) - required without a ctx: id of the live chat session
///     that owns it. Returns `(nil, "session not live: <id>")` once that
///     session has ended.
///   `scope` (string?) - only without a ctx: `"task"` (default) or
///     `"session"`, see above.
///   `checkpoint` (userdata?) - continue the conversation saved by `Session:checkpoint()`
///     or `maki.agent.load_checkpoint`. Requires `session_read`. Tools and
///     permissions still come from the new session.
///   `fork` (string?) - id of a live chat session to start from, see above.
///     Requires `session_read`. Cannot be combined with `checkpoint`, `tools`
///     or `system`, since the chat brings its own.
///   `only` (string[]?) - only with `fork`: names of the tools it may run.
///     `{}` means none. Default: every tool `audience` can use. MCP tools
///     follow `mcp` instead.
///   `model_spec` (string?) - model spec string to use instead of the parent model. Naming the parent's own model keeps the parent's resolved model, cap included.
///     A `fork` defaults to the model its chat last ran on.
///   `system` (string?) - system prompt. Defaults to empty.
///   `tools` (table?) - tool definitions array (from `maki.agent.tools()`).
///   `local_tools` (table?) - map of `name -> spec` for Lua-backed tools. Each spec
///     requires `description` (string), `input_schema` (table), and
///     `handler` (function). The handler receives the input table and must return
///     `(string)` or `(nil, err)`. Optional `audiences` (string[]) gates who may
///     call it, the same way `maki.api.register_tool` does. The default is the
///     model alone, so a script cannot reach it through `code_execution`.
///   `name` (string?) - display name for logs and UI.
///   `audience` (string?) - tool audience for capability gating. Default: `"general_sub"`.
///   `mcp` (boolean?) - give the session MCP tools. Their definitions are
///     injected each turn (deferred behind `tool_search`), so do not put MCP
///     definitions in `tools`. A `fork` lists the chat's MCP tools either way,
///     and this lets it call them. Default: `false`.
///   `thinking` (string|integer?) - thinking mode: `"off"`, `"adaptive"`, an
///     effort level (`"minimal"`, `"low"`, `"medium"`, `"high"`, `"xhigh"`,
///     `"max"`), or a budget integer (token count). Inherits the parent
///     setting if omitted, and is capped at it otherwise.
///   `fast` (boolean?) - use fast mode. Inherits parent setting if omitted.
/// @return (Session?, string?) Session handle, or `(nil, err)` on failure.
/// @example
/// local tools = maki.agent.tools(ctx, { audience = "general_sub" })
/// local sess, err = maki.agent.session(ctx, {
///   system = "You are a research assistant.",
///   tools = tools,
///   name = "researcher",
/// })
/// if err then error(err) end
///
/// -- Close before handling the error, so no path leaves the session open.
/// local result, prompt_err = sess:prompt("Summarize this file.")
/// sess:close()
/// if prompt_err then error(prompt_err) end
///
/// -- Ask about a live chat on its warm cache, with no tools to run.
/// local side, fork_err = maki.agent.session(ctx, { fork = id, only = {} })
/// if fork_err then error(fork_err) end
/// local answer = side:prompt("Answer from this chat only: why sqlite?")
/// side:close()
#[lua_fn]
async fn session(
    lua: Lua,
    #[ctx] plugin: Arc<str>,
    #[ctx] perms: PluginPermissions,
    ctx: LuaEither<UserDataRef<LuaCtx>, Table>,
    opts: Option<Table>,
) -> LuaResult<Pair<mlua::AnyUserData>> {
    let (agent_ctx, opts, owner) = match ctx {
        LuaEither::Left(ctx) => (
            try_pair!(dispatch_ctx(&ctx, "session")).clone(),
            required_opts(opts)?,
            None,
        ),
        LuaEither::Right(opts) => {
            require(&lua, &perms, Permission::Agent)?;
            let Some((task, _)) = active_task_cancel(&lua) else {
                return Ok(err_pair(TASK_REQUIRED_ERR));
            };
            let task = parse_scope(opts.opt("scope")?, task)?;
            // A child of the task's token would leave a watcher waiting on it
            // until it fires. An autocmd's token never fires, so every open
            // would leak one. The entry keeps this trigger instead, and the
            // entry goes away when the task ends.
            let (cancel, token) = CancelToken::new();
            let (session, agent_ctx) = try_pair!(seed_ctx(&opts, token)?);
            (agent_ctx, opts, Some((session, task, cancel)))
        }
    };
    let checkpoint = opts
        .opt::<UserDataRef<SessionCheckpoint>>("checkpoint")?
        .map(|saved| Arc::clone(&saved.0));
    let fork: Option<String> = opts.opt("fork")?;
    let only: Option<Vec<String>> = opts.opt("only")?;
    let model_spec: Option<String> = opts.opt("model_spec")?;
    let system: Option<String> = opts.opt("system")?;
    let tools_val: Option<LuaValue> = opts.opt("tools")?;
    let local_tools_tbl: Option<Table> = opts.opt("local_tools")?;
    let name: Option<String> = opts.opt("name")?;
    let thinking_val: Option<LuaValue> = opts.opt("thinking")?;
    let audience = match opts.opt::<String>("audience")? {
        Some(s) => {
            try_pair!(ToolAudience::parse_name(&s).ok_or_else(|| format!("unknown audience: {s}")))
        }
        None => DEFAULT_SESSION_AUDIENCE,
    };
    let fast: Option<bool> = opts.opt("fast")?;
    let mcp_enabled: bool = opts.opt::<bool>("mcp")?.unwrap_or(false);

    if fork.is_some() && (checkpoint.is_some() || tools_val.is_some() || system.is_some()) {
        return Ok(err_pair(FORK_CONFLICT_ERR));
    }
    if only.is_some() && fork.is_none() {
        return Ok(err_pair(ONLY_WITHOUT_FORK_ERR));
    }
    if fork.is_some() || checkpoint.is_some() {
        require(&lua, &perms, Permission::SessionRead)?;
    }
    let fork = match fork {
        Some(id) => Some(try_pair!(fork_origin(&id))),
        None => None,
    };
    // The cache is on the model the chat's array was fitted for.
    let model_spec = model_spec.or_else(|| Some(fork.as_ref()?.tools.as_ref()?.model.clone()));

    let (model, provider): (Model, Arc<dyn provider::Provider>) = match model_spec.as_deref() {
        // Re-resolving the parent's own spec would drop what the spec cannot
        // carry, like a session context cap, so the child keeps the parent's
        // resolved model.
        Some(spec) if spec == agent_ctx.model.spec() => (
            Model::clone(&agent_ctx.model),
            Arc::clone(&agent_ctx.provider),
        ),
        Some(spec) => {
            let mut m =
                try_pair!(Model::from_spec_with_policy(spec, &agent_ctx.model_policy).await);
            let p = try_pair!(provider::from_model_async(&mut m, agent_ctx.timeouts).await);
            (m, Arc::from(p))
        }
        None => (
            Model::clone(&agent_ctx.model),
            Arc::clone(&agent_ctx.provider),
        ),
    };
    // A standalone task shows its model via SubagentInfo on the header; a
    // dispatching caller (batch) gets the same thing as a live annotation.
    if let Some(sink) = &agent_ctx.live_sink {
        let _ = sink.send(ToolLive::Annotation(model.spec()));
    }

    // Another model or one more tool misses the origin's cache, and then there
    // is no reason to list what can't run.
    let live = fork
        .as_ref()
        .and_then(|origin| origin.tools.as_ref().zip(origin.frame.as_ref()))
        .filter(|(sent, _)| {
            sent.model == model.spec() && local_tools_tbl.as_ref().is_none_or(Table::is_empty)
        });
    let listed = match (tools_val, live) {
        (Some(val), _) => lua_to_json(&lua, &val)?,
        (None, Some((sent, frame))) => base_tools(&sent.wire, frame),
        (None, None) if fork.is_some() => {
            let base = only.clone().map_or(ToolFilter::All, ToolFilter::Only);
            base_definitions(&agent_ctx, &model, base, audience, false, mcp_enabled)
        }
        (None, None) => JsonValue::Array(Vec::new()),
    };
    let JsonValue::Array(mut tools_json) = listed else {
        return Err(mlua::Error::runtime(TOOLS_ARRAY_ERR));
    };
    let mut callable: Vec<&str> = tools_json
        .iter()
        .filter_map(|def| def["name"].as_str())
        .collect();
    if live.is_some() {
        callable.retain(|name| fork_may_run(name, audience, only.as_deref()));
    }
    let reaches_mcp = mcp_enabled && agent_ctx.mcp.is_some();
    try_pair!(delegated_reach(
        &lua,
        &perms.now(&lua),
        &callable,
        reaches_mcp,
        fork.is_some(),
    ));
    let fork_callable: Option<Vec<String>> =
        live.map(|_| callable.into_iter().map(str::to_owned).collect());

    let mut local_map: HashMap<String, LocalTool> = HashMap::new();
    if let Some(tbl) = local_tools_tbl {
        for pair in tbl.pairs::<String, Table>() {
            let (name, spec) = pair?;
            let description = try_pair!(
                spec.get::<String>("description")
                    .map_err(|_| format!("local_tools.{name}: 'description' is required"))
            );
            let input_schema = lua_to_json(&lua, &spec.get::<LuaValue>("input_schema")?)?;
            let sanitized_schema = sanitize_tool_input_schema(input_schema);
            let handler = try_pair!(
                spec.get::<Function>("handler")
                    .map_err(|_| format!("local_tools.{name}: 'handler' is required"))
            );
            tools_json.push(serde_json::json!({
                "name": name,
                "description": description,
                "input_schema": sanitized_schema,
            }));
            let audience = parse_audience(spec.opt::<Table>("audiences")?, ToolAudience::MODEL)?;
            let weak = lua.weak();
            local_map.insert(
                name,
                maki_agent::tools::local_tool(audience, move |input, _ctx| {
                    let result = call_local_tool(&weak, &handler, &input);
                    Box::pin(async move { result })
                }),
            );
        }
    }

    // Numbers take the same route as strings: `parse_setting` already spells
    // out every accepted word and budget, so there is one grammar and one
    // error message instead of a second one per Lua number type.
    let requested_thinking = match thinking_val {
        None => None,
        Some(value) => {
            let setting = match &value {
                LuaValue::String(s) => s.to_str()?.to_owned(),
                LuaValue::Integer(n) => n.to_string(),
                LuaValue::Number(n) => n.to_string(),
                other => {
                    return Ok(err_pair(format!(
                        "thinking must be string or number, got {}",
                        other.type_name()
                    )));
                }
            };
            match StoredThinking::parse_setting(&setting) {
                Ok(stored) => Some(ThinkingConfig::from(stored)),
                Err(e) => return Ok(err_pair(format!("invalid thinking: {e}"))),
            }
        }
    };
    let opts = session_opts(
        requested_thinking,
        fast,
        agent_ctx.opts,
        &agent_ctx.model.spec(),
        &model,
    );

    // The array is the caller's, and the filter comes out of it, so whatever
    // the caller left out is also a name this session cannot dispatch or bind
    // inside its sandbox. Only a fork that sends its origin's array lists more.
    let definitions = JsonValue::Array(tools_json);
    let tools = match fork_callable {
        Some(callable) => RequestTools::with_callable(definitions, callable),
        None => RequestTools::assembled(definitions, &agent_ctx.config, &model),
    };
    let context = match &fork {
        Some(origin) => RunContext::forked(origin, tools, &model),
        None => RunContext::fixed(system.unwrap_or_default(), tools),
    };
    let mut history = match fork.as_ref().or(checkpoint.as_ref()) {
        Some(saved) => {
            History::restored(saved.messages.as_ref().clone()).with_frame(saved.frame.clone())
        }
        None => History::new(Vec::new()),
    };
    let mcp = agent_ctx
        .mcp
        .as_ref()
        .filter(|_| mcp_enabled)
        .map(|mcp| McpSession::new(McpHandle::clone(mcp), history.as_slice()));
    if let Some((sent, frame)) = live {
        let wire = Arc::clone(&sent.wire);
        history = history.with_live_frame(frame, wire, &context, mcp.as_ref(), &model);
    }

    let (stream_guard, sub_events) = event_stream();
    let sub_event_tx = stream_guard.sender(0);
    let parent_tx = agent_ctx.event_tx.clone();
    // A subagent can only ask the user if its parent can. Under `maki -p` or
    // a background session nobody reads the subagent's chat, so a fresh
    // channel would leave every prompt waiting until cancel. A session opened
    // inside another subagent has the same problem. The outer relay stamps
    // the inner asks as its own, so the user's answer lands on the outer
    // channel. Without a channel, `enforce` denies the call right away.
    let can_ask = agent_ctx.user_response_rx.is_some() && agent_ctx.task_id.is_none();
    let (answer_tx, answer_rx) = can_ask
        .then(unbounded_channel::<String>)
        .map(|(tx, rx)| (tx, Arc::new(AsyncMutex::new(rx))))
        .unzip();

    let subagent_info: Arc<OnceLock<SubagentInfo>> = Arc::new(OnceLock::new());
    let (done_tx, done_rx) = watch::channel((0, SessionStats::default()));
    let (feed, subscription) = watch::channel(None);
    // Doubles as the task id tools see. The fallback gets its own id: it keys
    // `subagent_cancels`, where two subagents sharing the session id would
    // collide.
    let ui_id = agent_ctx
        .tool_use_id
        .clone()
        .unwrap_or_else(|| format!("session-{}", MakiId::generate()));
    let name = name.unwrap_or_default();
    let registry = BackgroundTasks::of(&lua);
    let watched = host_ui(&lua).is_some();
    let adoption = match (&owner, &agent_ctx.call) {
        (None, Some(call)) => Some(Adoption {
            call: Arc::clone(call),
            watched,
            registry: registry.clone(),
            id: ui_id.clone(),
        }),
        _ => None,
    };
    let upstream = match &owner {
        Some((session, ..)) => Upstream::Chat {
            host: AgentSeed::live(*session).map(|seed| seed.events.clone()),
            watched,
            registry: registry.clone(),
            id: ui_id.clone(),
        },
        None => Upstream::Parent {
            tx: parent_tx,
            adoption: adoption.clone(),
        },
    };

    if owner.is_none()
        && let Some(sink) = &agent_ctx.live_sink
    {
        let _ = sink.send(ToolLive::Task(ui_id.clone()));
    }
    let checkpoints = Arc::new(CheckpointFile::default());
    tokio::spawn(relay_session_events(
        sub_events,
        upstream.clone(),
        Arc::clone(&subagent_info),
        done_tx,
        agent_ctx.live_sink.clone(),
        Some(subscription),
        Arc::clone(&checkpoints),
    ));

    // The control owns the session's token and the map only a handle: the run
    // reaches an unmoved session through the call's token anyway, and
    // draining the map at run end must leave a moved one running. A handle
    // under an id that is already cancelled fires at once.
    let control = Arc::new(SessionControl::new(&agent_ctx.cancel));
    // Several sessions can share one `ui_id`, so keep the slot and retire
    // only ours on close instead of clearing the whole key.
    let cancel_slot = agent_ctx
        .subagent_cancels
        .insert_handle(ui_id.clone(), control.handle());
    if let Some(adoption) = &adoption {
        let stub = SessionStub {
            ui_id: ui_id.clone(),
            plugin: Arc::clone(&plugin),
            name: name.clone(),
            control: Arc::clone(&control),
        };
        if let Some(home) = adoption.call.add_session(stub.clone()) {
            adopt_session(&adoption.registry, home, stub);
        }
    }

    let cancellation = Arc::new(SessionCancellation {
        parent_cancels: Arc::clone(&agent_ctx.subagent_cancels),
        ui_id,
        slot: cancel_slot,
        control,
        registry: registry.clone(),
        background: owner.is_some(),
        mailbox: SessionMailbox::register(MakiId::generate()),
        adoption,
        plugin: Arc::clone(&plugin),
        checkpoints,
    });
    if let Some(session) = &agent_ctx.session_id {
        cancellation
            .mailbox
            .track_task(&cancellation.ui_id, session.id());
    }
    // Their calls died with the session that moved them, and the model would
    // wait for them forever.
    cancellation
        .mailbox
        .restore_lost(&unsettled_receipts(history.as_slice()), history.as_slice());
    cancellation.end_mailbox_on_cancel();
    let background = match owner {
        Some((session, task, cancel)) => {
            try_pair!(registry.register(BackgroundTask {
                info: BackgroundInfo {
                    id: cancellation.ui_id.clone(),
                    plugin,
                    name: name.clone(),
                    kind: Kind::Agent,
                    started_at: now_epoch(),
                    cost: None,
                },
                session,
                task,
                stopped: None,
                control: Some(Arc::clone(&cancellation.control)),
                replied: false,
                cancel: Fire::Owned(cancel),
                mailbox: None,
                events: None,
            }));
            Some(Background {
                session,
                thinking: requested_thinking,
                fast,
            })
        }
        None => None,
    };
    info!(
        name = %name,
        model = %model.id,
        background = background.is_some(),
        "subagent session opened"
    );

    let context: RunContextBuilder = Arc::new(move |_, _| Box::pin(ready(context.clone())));

    let state = RunState {
        params: AgentParams {
            provider,
            model,
            config: agent_ctx.config.clone(),
            tool_output_lines: maki_config::ToolOutputLines::default(),
            permissions: Arc::clone(&agent_ctx.permissions),
            session_id: agent_ctx.session_id.clone(),
            // Once the call moves nobody watches its writes, so they honour
            // plan mode from then on, as other background work does.
            background_for: match (&agent_ctx.background_for, &agent_ctx.call) {
                (BackgroundFor::None, Some(call)) => BackgroundFor::Call(Arc::clone(call)),
                (inherited, _) => inherited.clone(),
            },
            task_id: Some(Arc::from(cancellation.ui_id.as_str())),
            mailbox: Some(cancellation.mailbox.clone()),
            timeouts: agent_ctx.timeouts,
            // Shared with the parent, not fresh: a lock that a subagent does
            // not take is no lock at all once two of them edit one file, and a
            // subagent starting with an empty read history would overwrite
            // whatever its parent read without ever being told it was stale.
            file_access: Arc::clone(&agent_ctx.file_access),
            prompt_slots: Arc::clone(&agent_ctx.prompt_slots),
            subagent_cancels: Arc::new(CancelMap::new()),
            ledger: RunLedger::child(&agent_ctx.ledger),
            audience,
            model_policy: Arc::clone(&agent_ctx.model_policy),
        },
        context,
        opts,
        mode: fork.as_deref().map(told_mode).unwrap_or_default(),
        mcp,
        history: history
            .with_call_ids(agent_ctx.call_ids.clone())
            .with_mirror(Arc::clone(cancellation.control.transcript()))
            .reporting_to(sub_event_tx.clone()),
        gauge: ContextGauge::default(),
        loaded_instructions: LoadedInstructions::new(),
        instruction_files: Arc::clone(&agent_ctx.instruction_files),
        sub_event_tx,
        stream_guard: Some(stream_guard),
        answer_rx,
        answer_tx,
        reauth: agent_ctx.reauth,
        cancellation: Arc::clone(&cancellation),
        upstream,
        subagent_info,
        local_tools: Arc::new(local_map),
        name,
        done: done_rx,
        background,
    };

    if state.background.is_some() {
        let info = SubagentInfo {
            parent_tool_use_id: state.cancellation.ui_id.clone(),
            name: state.name.clone(),
            prompt: None,
            model: Some(state.params.model.spec()),
            opts: Some(state.opts),
            answer_tx: None,
            control: Arc::clone(&state.cancellation.control),
            parent_call: None,
            plugin: Some(Arc::clone(&state.cancellation.plugin)),
        };
        state.upstream.open_task(info.clone());
        let _ = state.subagent_info.set(info);
    }

    let sess = lua.create_userdata(LuaSession {
        inner: Arc::new(AsyncMutex::new(SessionState {
            run: state,
            feed,
            card: None,
        })),
        cancellation,
        perms,
    })?;
    Ok((Some(sess), None))
}

/// List the sessions plugins opened on a chat session without a `ctx`, see
/// [maki.agent.session](#maki-agent-session).
///
/// Each entry has these fields:
///   `id` (string) Session id.
///   `session` (string) Chat session it belongs to.
///   `plugin` (string) Plugin that opened it.
///   `name` (string) Name given at open.
///   `status` (string) `"working"` while a `:prompt()` runs a turn or waits
///     on calls moved to the background, otherwise `"idle"`.
///   `started_at` (integer) Unix seconds.
///   `cost` (number?) Dollars billed so far, updated after each turn. nil until
///     a priced turn ends.
///
/// @param opts table Required fields:
///   `session` (string) - id of the chat session.
/// @return (table?, string?) Array of entries, or `(nil, err)` on failure.
/// @example
/// for _, s in ipairs(maki.agent.list({ session = id })) do
///   print(s.plugin, s.name, s.status, os.time() - s.started_at)
/// end
#[lua_fn]
fn list(lua: &Lua, opts: Table) -> LuaResult<Pair<Table>> {
    let session = try_pair!(required_session(Some(&opts))?);
    let out = lua.create_table()?;
    for (entry, activity) in BackgroundTasks::of(lua).list_agents(session) {
        let status = match activity {
            Activity::Running | Activity::Waiting => WORKING_STATUS,
            Activity::Idle => IDLE_STATUS,
        };
        let t = lua.create_table()?;
        t.set("status", status)?;
        t.set("id", entry.id)?;
        t.set("session", session.to_string())?;
        t.set("plugin", &*entry.plugin)?;
        t.set("name", entry.name)?;
        t.set("started_at", entry.started_at)?;
        t.set("cost", entry.cost)?;
        out.push(t)?;
    }
    Ok((Some(out), None))
}

lua_table! {
    /// Subagent primitives for plugins that need to talk to an LLM.
    ///
    /// This module gives you the building blocks: resolve which model to use,
    /// build a system prompt, list available tools, call a tool directly, or
    /// open a full session with its own conversation history.
    ///
    /// Policy like retries, validation, and concurrency lives in the calling
    /// plugin, not here.
    ///
    /// ```lua
    /// local tools = maki.agent.tools(ctx, { audience = "general_sub" })
    /// local sess = maki.agent.session(ctx, {
    ///   system = "You are a helpful assistant.",
    ///   tools = tools,
    /// })
    /// local r = sess:prompt("Hello!")
    /// print(r.text)
    /// sess:close()
    /// ```
    ///
    /// A CI monitor for each chat session the user opens. It wakes the agent
    /// once when CI turns red and stays quiet until CI is green again. Each
    /// wake costs a full agent turn, and the model words the same failure
    /// differently every round, so comparing replies would wake it every time.
    /// `SessionFocusChanged` also fires after `/reload`, so the monitor comes
    /// back on its own.
    ///
    /// ```lua
    /// local tasks, failing = {}, {}
    ///
    /// local function start(sid)
    ///   if tasks[sid] then return end
    ///   tasks[sid] = maki.async.spawn(function()
    ///     while true do
    ///       maki.async.sleep(5 * 60 * 1000)
    ///       -- Prompts are denied here, so this needs an allow rule like `gh run list *`.
    ///       local sess = maki.agent.session({
    ///         session = sid,
    ///         name = "ci-monitor",
    ///         system = "Run `gh run list -L 3`. Reply exactly OK if all runs passed, else a 3-line failure summary.",
    ///         tools = (maki.agent.tools({ session = sid, audience = "general_sub", only = { "bash" } })),
    ///       })
    ///       -- nil once the chat session is gone. SessionEnd below stops the loop.
    ///       if sess then
    ///         local r, err = sess:prompt("Check CI now.")
    ///         sess:close()
    ///         local text = not err and r.text:match("^%s*(.-)%s*$")
    ///         if text == "OK" or text == "OK." then
    ///           failing[sid] = nil
    ///         elseif text and text ~= "" and not failing[sid] then
    ///           failing[sid] = true
    ///           maki.session.notify("[ci-monitor] " .. text, { session = sid, wake = true })
    ///         end
    ///       end
    ///     end
    ///   end)
    /// end
    ///
    /// maki.api.create_autocmd("SessionFocusChanged", {
    ///   callback = function(ev) start(ev.data.session_id) end,
    /// })
    /// maki.api.create_autocmd("SessionEnd", {
    ///   callback = function(ev)
    ///     local sid = ev.data.session_id
    ///     if tasks[sid] then tasks[sid]:cancel() end
    ///     tasks[sid], failing[sid] = nil, nil
    ///   end,
    /// })
    /// ```
    "maki.agent" => pub(crate) fn create_agent_table(plugin: Arc<str>, perms: PluginPermissions), DOCS [
        resolve_model, system_prompt, tools, callable_tools, call_tool,
        session(plugin, perms), list, load_checkpoint(perms),
    ]
}

/// Must use `call_async`, not `call`: callbacks that yield (highlight,
/// markdown) hit the C-call boundary otherwise.
struct LiveCallbacks<'a> {
    tool: &'a str,
    /// The tool that called `call_tool`. A child's "allowed by" mark goes on
    /// its row when there is no `on_annotation` to show it.
    caller: ToolContext,
    on_buf: Option<Function>,
    on_ann: Option<Function>,
    on_usage: Option<Function>,
    on_movable: Option<Function>,
    on_task: Option<Function>,
}

impl LiveCallbacks<'_> {
    async fn deliver(&self, ev: ToolLive) {
        let res = match ev {
            ToolLive::Buf(buf) => call_opt(&self.on_buf, BufHandle::foreign(buf)).await,
            ToolLive::Annotation(ann) => call_opt(&self.on_ann, ann).await,
            ToolLive::Usage(usage) => call_opt(&self.on_usage, usage).await,
            ToolLive::AllowedBy(plugin) if self.on_ann.is_some() => {
                call_opt(&self.on_ann, format!("{ALLOWED_BY} {plugin}")).await
            }
            ToolLive::AllowedBy(plugin) => {
                tool_dispatch::mark_allowed_by(&self.caller, plugin);
                None
            }
            ToolLive::Movable(movable) => call_opt(&self.on_movable, movable).await,
            ToolLive::Task(id) => call_opt(&self.on_task, id).await,
        };
        if let Some(Err(e)) = res {
            tracing::warn!(tool = self.tool, error = %e, "call_tool callback failed");
        }
    }
}

async fn call_opt(f: &Option<Function>, arg: impl IntoLuaMulti) -> Option<LuaResult<()>> {
    match f {
        Some(f) => Some(f.call_async::<()>(arg).await),
        None => None,
    }
}

/// Like `interpreter_bridge::dispatch`, but keeps the full `ToolDoneEvent`
/// (the annotation lives there) and feeds live events to `cbs` while the
/// child runs.
async fn dispatch_racing_live(
    tctx: &ToolContext,
    name: &str,
    input: &JsonValue,
    mut rx: UnboundedReceiver<ToolLive>,
    cbs: &LiveCallbacks<'_>,
) -> ToolDoneEvent {
    let mut run = pin!(tool_dispatch::run(
        String::new(),
        name,
        input,
        tctx,
        CallOrigin::Nested
    ));
    loop {
        tokio::select! {
            biased;
            done = &mut run => {
                rx.close();
                while let Some(ev) = rx.recv().await {
                    cbs.deliver(ev).await;
                }
                return done;
            }
            // Once the sender is gone this arm is off and only the run is left.
            Some(ev) = rx.recv() => cbs.deliver(ev).await,
        }
    }
}

struct RunState {
    params: AgentParams,
    /// The caller's prompt and tools, fixed for the session's life.
    context: RunContextBuilder,
    /// Already reconciled against `params.model`, so every reader agrees.
    opts: RequestOptions,
    /// Build, unless it forked a chat that is in plan mode.
    mode: AgentMode,
    /// Fresh per session so `tool_search` loads never leak between a
    /// subagent and its parent.
    mcp: Option<McpSession>,
    history: History,
    /// Travels with `history`: a subagent session spans many runs, and a gauge
    /// rebuilt per run would forget every measurement it made.
    gauge: ContextGauge,
    /// Fresh per session, not per prompt: the parent's set would hide files
    /// this model never saw, and a per-run set would inject the same file on
    /// every turn.
    loaded_instructions: LoadedInstructions,
    instruction_files: Arc<Vec<String>>,
    sub_event_tx: EventSender,
    /// Dropped on close, which ends the relay task. Tool contexts keep
    /// [`EventSender`] clones alive past the run, so the relay cannot key off
    /// sender disconnect. `None` once closed.
    stream_guard: Option<EventStreamGuard>,
    answer_rx: Option<Arc<AsyncMutex<UnboundedReceiver<String>>>>,
    answer_tx: Option<UnboundedSender<String>>,
    reauth: bool,
    cancellation: Arc<SessionCancellation>,
    upstream: Upstream,
    subagent_info: Arc<OnceLock<SubagentInfo>>,
    local_tools: LocalTools,
    name: String,
    done: watch::Receiver<(u64, SessionStats)>,
    background: Option<Background>,
}

/// The run sits apart from the feed and the card because a prompt lends the
/// run to `run_turns` while it paints the card from the feed.
struct SessionState {
    run: RunState,
    feed: watch::Sender<Option<PromptFeed>>,
    /// Kept between prompts, so a nudge goes on counting on the same card.
    card: Option<Card>,
}

struct Background {
    session: MakiId,
    /// What the plugin asked for at open. We keep it because every prompt caps
    /// it again against the chat as it is at that moment.
    thinking: Option<ThinkingConfig>,
    fast: Option<bool>,
}

/// A failed or dropped run emits no `Done`. Its error goes through the same
/// FIFO so the relay can acknowledge the run and settle its tab's spend.
pub(crate) struct PromptSettle {
    event_tx: EventSender,
    ledger: Arc<RunLedger>,
    outcome: Option<AgentEvent>,
}

impl PromptSettle {
    pub(crate) fn new(event_tx: EventSender, ledger: Arc<RunLedger>) -> Self {
        Self {
            event_tx,
            ledger,
            outcome: Some(cancelled_run()),
        }
    }
}

/// What a run ends on in its tab until it ends on its own.
fn cancelled_run() -> AgentEvent {
    AgentEvent::Error {
        message: CANCELLED_MSG.to_owned(),
        auth: false,
        totals: RunTotals::default(),
    }
}

impl Drop for PromptSettle {
    fn drop(&mut self) {
        if let Some(mut outcome) = self.outcome.take() {
            if let AgentEvent::Error { totals, .. } = &mut outcome {
                *totals = self.ledger.totals();
            }
            let _ = self.event_tx.send(outcome);
        }
    }
}

impl RunState {
    /// Only the first close sends the history upstream.
    fn close(&mut self) {
        if self.stream_guard.take().is_none() {
            return;
        }
        self.cancellation.close();
        let usage = self.params.ledger.totals().usage;
        let history = std::mem::replace(&mut self.history, History::new(Vec::new()));
        // Every handle and tab holding the control would keep the whole
        // transcript alive, and nothing reads an ended session's. Cleared
        // first, so `into_vec` owns the messages instead of copying them.
        self.cancellation.control.transcript().store(Arc::default());
        let messages = history.into_vec();
        let adopted = self.upstream.adopted();
        adopted
            .as_ref()
            .unwrap_or(&self.upstream)
            .send_history(&self.cancellation.ui_id, messages);
        info!(
            name = %self.name,
            duration_ms = self.cancellation.control.opened().elapsed().as_millis() as u64,
            input_tokens = usage.total_input(),
            output_tokens = usage.output,
            "subagent session closed",
        );
    }

    fn agent(&mut self) -> Agent<'_> {
        let agent = Agent::new(
            self.params.clone(),
            AgentRunParams {
                history: &mut self.history,
                gauge: &mut self.gauge,
                event_tx: self.sub_event_tx.clone(),
                context: Arc::clone(&self.context),
            },
        )
        .with_reauth(self.reauth)
        .with_loaded_instructions(
            self.loaded_instructions.clone(),
            Arc::clone(&self.instruction_files),
        )
        .with_mcp(self.mcp.clone())
        .with_local_tools(Arc::clone(&self.local_tools));
        match &self.answer_rx {
            Some(rx) => agent.with_user_response_rx(Arc::clone(rx)),
            None => agent,
        }
    }
}

/// The last reply is the answer: a resume with nothing new to answer leaves
/// the one before it standing. When the output limit cut it, the replies it
/// continues are part of it too.
fn final_answer(messages: &[Message]) -> String {
    let is_reply = |m: &&Message| matches!(m.role, Role::Assistant);
    let mut newest_first = messages.iter().rev().skip_while(|m| !is_reply(m));
    let mut parts = Vec::new();
    while let Some(reply) = newest_first.next().filter(is_reply) {
        parts.extend(reply.content.iter().find_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        }));
        if !newest_first.next().is_some_and(asks_to_go_on) {
            break;
        }
    }
    // A part that came back empty is only a marker, not text of the answer.
    if parts.len() > 1 {
        parts.retain(|text| *text != EMPTY_RESPONSE_MARKER);
    }
    parts.reverse();
    parts.concat()
}

fn unsettled_receipts(history: &[Message]) -> Vec<String> {
    let settled: HashSet<&String> = history
        .iter()
        .filter_map(Message::settles)
        .map(|settled| &settled.task)
        .collect();
    history
        .iter()
        .flat_map(|message| &message.receipts)
        .filter(|id| !settled.contains(id))
        .cloned()
        .collect()
}

/// Hooks one `:prompt()` into [`run_turns`]. For a background session it also
/// keeps the tab told how each run went.
struct PromptHost<'a> {
    state: &'a mut RunState,
    settle: Option<PromptSettle>,
}

impl TurnHost for PromptHost<'_> {
    fn agent(&mut self) -> Agent<'_> {
        let tx = &mut self.state.sub_event_tx;
        *tx = tx.with_run_id(tx.run_id() + 1);
        self.settle = Some(PromptSettle::new(
            tx.clone(),
            Arc::clone(&self.state.params.ledger),
        ));
        self.state.agent()
    }

    /// Before the run is judged, so a prompt Esc or an error cut short still
    /// leaves what it streamed in the tab's transcript. A monitor nobody
    /// closes would otherwise keep it in memory until the plugin unloads.
    fn run_ended(&mut self, finished: Option<&Result<DoneReason, AgentError>>) {
        // A run that lost the race keeps the `cancelled` it started with.
        if let (Some(settle), Some(result)) = (&mut self.settle, finished) {
            settle.outcome = result
                .as_ref()
                .err()
                .map(|e| AgentEvent::error(e, RunTotals::default()));
        }
        let state = &mut *self.state;
        if state.background.is_some() {
            state
                .upstream
                .send_history(&state.cancellation.ui_id, state.history.as_slice().to_vec());
        }
    }
}

struct LuaSession {
    inner: Arc<AsyncMutex<SessionState>>,
    /// Kept outside the lock, which a running prompt holds for the whole run,
    /// so `send` and `close` still reach the session.
    cancellation: Arc<SessionCancellation>,
    /// The opening plugin's grants, since a method gets none of its own.
    perms: PluginPermissions,
}

struct SessionCancellation {
    parent_cancels: Arc<CancelMap<String>>,
    ui_id: String,
    slot: CancelSlot,
    /// How everyone reaches the session: its inbox, its status and the one
    /// record of how it ended. The host gets it through [`SubagentInfo`], the
    /// model through the registry.
    control: Arc<SessionControl>,
    registry: BackgroundTasks,
    /// Opened by chat session id, so `registry` holds an entry under `ui_id`.
    background: bool,
    /// Where calls moved off this session's runs report, for the session's
    /// whole life, so a later prompt still hears of a call an earlier one moved.
    mailbox: SessionMailbox,
    adoption: Option<Adoption>,
    /// See [`SubagentInfo::plugin`].
    plugin: Arc<str>,
    /// Out here with the rest of what the relay and `close` share, since a
    /// running prompt holds the session lock.
    checkpoints: Arc<CheckpointFile>,
}

impl SessionCancellation {
    /// See [`SubagentInfo::parent_call`].
    fn parent_call(&self) -> Option<String> {
        let call = self.adoption.as_ref()?.call.id();
        (call != self.ui_id).then(|| call.to_owned())
    }

    /// Ends the session as closed, unless something ended it first.
    fn close(&self) {
        self.control.end(EndReason::Closed);
        self.parent_cancels.retire(&self.ui_id, self.slot);
        if self.background {
            self.registry.remove(&self.ui_id);
        }
        self.end_mailbox();
        if let Some(adoption) = &self.adoption {
            adoption.release(&self.control);
        }
    }

    /// No run of this session reads its mailbox again, so the calls it moved
    /// stop instead of reporting to nobody.
    fn end_mailbox(&self) {
        self.registry.end_mailbox(&self.mailbox);
        self.mailbox.untrack_task(&self.ui_id);
    }

    /// The session's token can fire with no prompt left to notice: the task
    /// that opened it ends between prompts, or the prompt waiting on it was
    /// dropped. Closing the session fires it too, so this never outlives it.
    fn end_mailbox_on_cancel(&self) {
        let token = self.control.token();
        let registry = self.registry.clone();
        let mailbox = self.mailbox.clone();
        let task_id = self.ui_id.clone();
        tokio::spawn(async move {
            token.cancelled().await;
            registry.end_mailbox(&mailbox);
            mailbox.untrack_task(&task_id);
        });
    }
}

impl Drop for SessionCancellation {
    fn drop(&mut self) {
        self.close();
    }
}

impl LuaSession {
    /// A task of its own, because the host can drop a handler that awaits
    /// `:close()` on a slow disk, and the history would never reach the parent.
    fn finish(&self) -> JoinHandle<()> {
        let inner = Arc::clone(&self.inner);
        let checkpoints = Arc::clone(&self.cancellation.checkpoints);
        tokio::spawn(async move {
            let mut state = inner.lock().await;
            checkpoints.finish().await;
            state.run.close();
        })
    }
}

impl Drop for LuaSession {
    fn drop(&mut self) {
        self.cancellation.close();
        match self.inner.try_lock() {
            Ok(mut s) => s.run.close(),
            // A prompt is still in flight, and a drop cannot wait for it.
            Err(_) => {
                self.finish();
            }
        }
    }
}

pub(crate) fn plugin_input(message: String, opts: RequestOptions) -> AgentInput {
    AgentInput {
        message,
        mode: AgentMode::Build,
        images: Vec::new(),
        preamble: Vec::new(),
        earlier: Vec::new(),
        thinking: opts.thinking,
        fast: opts.fast,
        workflow: false,
        prompt: None,
        source: InputSource::Plugin,
    }
}

/// How a sent message reaches the subagent, from `{ interrupt = bool }`.
pub(crate) fn delivery(opts: Option<&Table>) -> Delivery {
    if opts.opt_bool(INTERRUPT_OPT) == Some(true) {
        Delivery::Interrupt
    } else {
        Delivery::NextTurn
    }
}

/// Send a message to the subagent and wait for its full response. The agent
/// loop runs to completion, calling tools as needed. Conversation history is
/// kept across calls, so you can have a multi-turn conversation.
///
/// The returned table has fields: `text` (string), `duration_ms` (integer),
/// `input_tokens` (integer), `output_tokens` (integer),
/// `cache_read_input_tokens` (integer), `cache_creation_input_tokens`
/// (integer). `input_tokens` counts every input token, cached ones included.
/// `text` is an empty string when the subagent produced no text block (e.g.
/// it only called tools). `stats` counts this session's own work since it
/// opened, even without a view: `turns` (completed model responses),
/// `tool_calls` (completed calls, including errors), and
/// `failed_tool_calls`. A new session starts at zero, even when opened from
/// a checkpoint or a fork.
///
/// A tool call the user moves to the background (Ctrl+B in the session's tab)
/// keeps the prompt waiting. When the call finishes, the subagent gets its
/// result and runs another turn, and `text` is that last turn's. Closing the
/// session, or the end of the task that opened it, stops such calls.
///
/// `view` draws recent steps into a buffer. Use a scratch buffer and pass
/// it to `ctx:live_buf()` to show it on a tool row. Reuse the buffer across
/// prompts to keep recent steps. While the prompt runs, clicks expand steps
/// unless the buffer has its own click handler. Return `false` from that
/// handler to let the view handle the click. The final frame stays until
/// you replace it, for example with the tool result's `body`.
///
/// `on_event` observes this prompt's own activity, with or without a view.
/// It receives a table for each event in order. It must not yield. An error
/// disables the callback for the rest of the prompt. Event fields by `kind`:
///
/// - `tool_start`: `tool_id`, `tool`.
/// - `tool_done`: `tool_id`, `tool`, `is_error`. A rejected call can finish
///   without a start.
/// - `turn_complete`: `input_tokens`, `output_tokens`, `context_size` (if
///   known), `context_window`. Fires before the response's tools run.
/// - `retry`: `attempt`.
///
/// @param message string User message to send.
/// @param opts table? Optional fields:
///   `on_event` (function?) - observe tool calls, model turns and retries.
///   `view` (Buf?) - buffer from `maki.ui.buf` to draw the live card into.
///   `lines` (integer?) - steps the card shows, shared with the line for a
///     wait. The top row and an open step's details come on top. Clamped to 1
///     to 12. Default: 3.
/// @return (table?, string?) Result table on success, or `(nil, err)` on
/// failure. A run cut short after streaming some text hands you both: the
/// error and a `{ text = <what it streamed> }` table. `"cancelled"` means the
/// task that opened or prompted the session ended. `"session closed"` means
/// `:close()` ended it. `"stopped by user"` means Esc in its tab stopped it,
/// and `"stopped by parent agent"` that the model stopped the background task
/// it runs in. Every later prompt answers the same.
/// @example
/// local r, err = sess:prompt("What files are in this project?", {
///   on_event = function(ev)
///     if ev.kind == "tool_done" and ev.is_error then
///       maki.log.warn(ev.tool .. " failed")
///     end
///   end,
/// })
/// if err then error(err) end
/// print(r.text)
/// print(r.input_tokens .. " input, " .. r.output_tokens .. " output tokens")
#[lua_fn]
async fn prompt(
    lua: Lua,
    this: UserDataRef<LuaSession>,
    message: String,
    opts: Option<Table>,
) -> LuaResult<Pair<Table>> {
    let view = View::from_opts(opts.as_ref())?;
    let on_event = opts.as_ref().opt::<Function>(ON_EVENT_OPT)?;
    // The session's own token fires only when the task that opened it ends.
    // Esc on a tool handler fires that handler's token, and the handler may not
    // be the opener. So a background prompt races the caller's token, from the
    // wait for the session lock to the end of the run, or the handler would sit
    // there until the host gives up on it. Only the caller's own stack knows
    // which task it is, so this has to happen before the first await.
    let caller_cancel = match (this.cancellation.background, active_task_cancel(&lua)) {
        (false, _) => None,
        (true, Some((_, cancel))) => Some(cancel),
        (true, None) => return Ok(err_pair(TASK_REQUIRED_ERR)),
    };
    let inner = Arc::clone(&this.inner);
    let cancellation = Arc::clone(&this.cancellation);
    drop(this);
    let mut guard = match &caller_cancel {
        Some(cancel) => match cancel.race(inner.lock()).await {
            Ok(guard) => guard,
            Err(_) => return Ok(err_pair(CANCELLED_MSG)),
        },
        None => inner.lock().await,
    };
    let session = &mut *guard;
    let s = &mut session.run;
    let control = &cancellation.control;
    if let Some(reason) = control.ended() {
        return Ok(err_pair(reason));
    }
    // The user can lower the effort while a monitor sits idle, so we ask the
    // seed again on every prompt. Plan mode is left out on purpose. Each write
    // checks it instead, see `AgentSeed::background_write_block`.
    if let Some(background) = &s.background {
        let Some(seed) = AgentSeed::live(background.session) else {
            return Ok(err_pair(not_live(background.session)));
        };
        let chat_spec = seed.model_slot.load().model.spec();
        s.opts = session_opts(
            background.thinking,
            background.fast,
            seed.chat_opts(),
            &chat_spec,
            &s.params.model,
        );
    }
    if s.background.is_none() && s.subagent_info.get().is_none() {
        let _ = s.subagent_info.set(SubagentInfo {
            parent_tool_use_id: cancellation.ui_id.clone(),
            name: s.name.clone(),
            prompt: Some(message.clone()),
            model: Some(s.params.model.spec()),
            opts: Some(s.opts),
            answer_tx: s.answer_tx.take(),
            control: Arc::clone(control),
            parent_call: cancellation.parent_call(),
            plugin: Some(Arc::clone(&cancellation.plugin)),
        });
    }
    // The run only reads the inbox after a turn, so a message sent while we
    // sat idle would cost a reply that ignores it plus one more turn. It rides
    // in front of the prompt instead.
    let earlier = control.take_waiting(&s.sub_event_tx);
    // The tab opened with the session, so every prompt shows up the way a
    // queued message does.
    if s.background.is_some() {
        let _ = s.sub_event_tx.send(AgentEvent::QueueItemConsumed {
            text: message.clone(),
            images: Vec::new(),
        });
    }

    // A cancel drops the run future, here in the race or with the whole task,
    // so the last run never got to clean up after itself. It may have left tool
    // calls without results, and the provider rejects those. The session lives
    // on, so we close them before going again.
    s.history.close_dangling_tool_calls(UNAVAILABLE_RESULT);
    s.history.start_prompt();
    let input = AgentInput {
        earlier,
        mode: s.mode.clone(),
        ..plugin_input(message, s.opts)
    };
    let (tx, mut feed) = unbounded_channel();
    let _click = if let Some(view) = &view {
        default_click(&view.buf, || {
            let sender = tx.clone();
            lua.create_function(move |_, event: Table| {
                let _ = sender.send(SessionActivity::Click(event.raw_get::<usize>("row")?));
                Ok(())
            })
        })?
    } else {
        None
    };
    session.feed.send_replace(
        (view.is_some() || on_event.is_some()).then_some(PromptFeed {
            first_run: s.sub_event_tx.run_id() + 1,
            view: view.is_some(),
            observe: on_event.is_some(),
            tx,
        }),
    );
    let card = view.map(|view| {
        let card = Card::for_view(&mut session.card, view, owed_paints(&lua));
        card.stats = s.done.borrow().1.clone();
        card
    });
    let mut painter = Painter::new(&mut feed, card, on_event);
    let mut host = PromptHost {
        state: &mut *s,
        settle: None,
    };
    let turns = painter
        .race(run_turns(
            control,
            &cancellation.mailbox,
            caller_cancel.as_ref(),
            &mut host,
            input,
        ))
        .await;
    drop(host);
    // Its own token fired, so no run of this session will read what its moved
    // calls report. A caller's cancel alone leaves them for the next prompt.
    if control.ended().is_some() {
        cancellation.end_mailbox();
    }
    let last_run = s.sub_event_tx.run_id();
    if s.done.wait_for(|(id, _)| *id == last_run).await.is_err() {
        tracing::warn!(name = %s.name, "subagent event relay stopped, live usage may lag");
    }
    painter.finish(turns.is_ok());
    // Only this call's messages count: older turns may hold stale preamble
    // text.
    let messages = s.history.since_prompt();
    if let Err(cut_short) = turns {
        // The agent loop's empty-response retry leaves a synthetic "(empty)"
        // assistant marker that must not pass for a real response.
        let partial = messages
            .iter()
            .filter(|m| matches!(m.role, Role::Assistant))
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::Text { text } if text != EMPTY_RESPONSE_MARKER => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let tbl = if partial.is_empty() {
            None
        } else {
            let tbl = lua.create_table()?;
            tbl.set("text", partial)?;
            Some(tbl)
        };
        return Ok((tbl, Some(cut_short.to_string())));
    }
    let usage = s.params.ledger.totals().usage;

    let tbl = lua.create_table()?;
    tbl.set("text", final_answer(messages))?;
    tbl.set("duration_ms", control.opened().elapsed().as_millis() as u64)?;
    tbl.set("input_tokens", usage.total_input())?;
    tbl.set("output_tokens", usage.output)?;
    tbl.set("cache_read_input_tokens", usage.cache_read)?;
    tbl.set("cache_creation_input_tokens", usage.cache_creation)?;
    let stats = s.done.borrow().1.clone();
    tbl.set("stats", lua.to_value(&stats)?)?;
    Ok((Some(tbl), None))
}

/// Hand the subagent a message without waiting, delivered the same way as a
/// message typed in its tab. A running `:prompt()` picks it up at its next
/// turn boundary, once the current reply and its tool calls finish, and the
/// model reads it as an interrupt from its parent, not the user. The tab
/// draws it when it lands. Messages sent in a burst land together.
///
/// With no prompt running, or one already past its last turn, the message
/// waits. The next `:prompt()` sends it in the same request as its own
/// message, just before it, so the first reply already reads it.
///
/// With `interrupt`, a running `:prompt()` does not wait for the turn to end,
/// nor for moved calls. The reply stops and running tools are cancelled (bash
/// returns what it printed so far). The subagent then reads the message and
/// carries on with its history intact, and `:prompt()` returns its answer as
/// usual. If an `agent.user_message` layer drops the message, the subagent
/// picks up the cut work instead. With no prompt running, the message waits
/// like any other.
///
/// @param message string Message to deliver.
/// @param opts table? Optional fields:
///   `interrupt` (boolean?) - cut the running turn short. Default: `false`.
/// @return (boolean?, string?) `true`, or `(nil, err)` when the session takes
/// no more messages. The errors are the ones `:prompt()` refuses with. `true`
/// means queued, not delivered: a message still waiting when the session
/// closes is dropped.
/// @example
/// -- From another task, while `sess:prompt()` is still running.
/// local ok, err = sess:send("New finding: the bug is in parser.rs, focus there.")
/// if not ok then maki.log.warn(err) end
/// -- Stop a subagent heading the wrong way, mid tool call.
/// sess:send("Stop, the bug is in lexer.rs, not parser.rs.", { interrupt = true })
#[lua_fn]
fn send(
    _lua: &Lua,
    this: &LuaSession,
    message: String,
    opts: Option<Table>,
) -> LuaResult<Pair<bool>> {
    let delivery = delivery(opts.as_ref());
    // A sent message never picks the run's settings, so these are inert.
    let input = plugin_input(message, RequestOptions::default());
    Ok(pair(
        this.cancellation
            .control
            .send(input, delivery)
            .map(|()| true),
    ))
}

struct SessionCheckpoint(Arc<HistorySnapshot>);

impl UserData for SessionCheckpoint {}

/// Read a conversation a session kept with `Session:save_to()`, in this process
/// or an earlier one, to pass as `checkpoint` to `maki.agent.session`. Requires
/// `fs_read` and `session_read`.
///
/// @param path string The file given to `Session:save_to()`.
/// @return (userdata?, string?) A checkpoint, or `(nil, err)` when the file is
/// missing, unreadable or holds no messages.
/// @example
/// local saved, err = maki.agent.load_checkpoint(path)
/// if not saved then return nil, err end
/// local sess, open_err = maki.agent.session(ctx, { checkpoint = saved })
/// if not sess then return nil, open_err end
/// local _, save_err = sess:save_to(path)
/// if save_err then maki.log.warn(save_err) end
#[lua_fn]
async fn load_checkpoint(
    lua: Lua,
    #[ctx] perms: PluginPermissions,
    path: String,
) -> LuaResult<Pair<SessionCheckpoint>> {
    require(&lua, &perms, Permission::FsRead)?;
    require(&lua, &perms, Permission::SessionRead)?;
    let path = try_pair!(make_absolute(&path));
    let read = spawn_blocking(move || checkpoint_file::load(&path))
        .await
        .map_err(mlua::Error::external)?;
    Ok(pair(
        read.map(|snapshot| SessionCheckpoint(Arc::new(snapshot))),
    ))
}

/// Keep an in-memory copy of the conversation to continue after `:close()`.
/// Pass the handle as `checkpoint` to `maki.agent.session`. It holds the
/// messages and their request prefix, not the running agent or its tools.
///
/// @return (userdata?) A checkpoint, or nil for an empty, active or ended session.
#[lua_fn]
fn checkpoint(_lua: &Lua, this: &LuaSession) -> LuaResult<Option<SessionCheckpoint>> {
    let control = &this.cancellation.control;
    let history = control.transcript().load_full();
    Ok((control.ended().is_none()
        && control.activity() == Activity::Idle
        && !history.messages.is_empty())
    .then_some(SessionCheckpoint(history)))
}

/// Keep the conversation in a file while the session runs. The file is
/// rewritten after every round and once more at `:close()`, so a process that
/// dies mid-run leaves the finished rounds, except possibly the newest one.
/// Read it back with `maki.agent.load_checkpoint`. Requires `fs_write`.
///
/// Call it before the first prompt. A session opened from a `checkpoint` has
/// its messages on disk once this returns. A failed write never stops the
/// session, and later rounds try again. A second call moves on to a new file.
///
/// @param path string File to write. Only this call creates its missing parent
/// directories, so one removed later stays gone.
/// @return (true?, string?) `true`, or nil and an error, also when the session
/// has ended.
/// @example
/// local sess, err = maki.agent.session(ctx, { tools = tools })
/// if not sess then error(err) end
/// local _, save_err = sess:save_to(maki.fs.joinpath(dir, sess:id() .. ".json"))
/// if save_err then maki.log.warn(save_err) end
/// local r, prompt_err = sess:prompt("Find the bug.")
/// sess:close()
#[lua_fn]
async fn save_to(
    lua: Lua,
    this: mlua::UserDataRef<LuaSession>,
    path: String,
) -> LuaResult<Pair<bool>> {
    require(&lua, &this.perms, Permission::FsWrite)?;
    let cancellation = Arc::clone(&this.cancellation);
    drop(this);
    if let Some(reason) = cancellation.control.ended() {
        return Ok(err_pair(reason));
    }
    let path = try_pair!(make_absolute(&path));
    let saved = cancellation
        .checkpoints
        .keep(path, Arc::clone(cancellation.control.transcript()))
        .await;
    Ok(pair(saved.map(|()| true)))
}

/// Close the session and flush its history back to the parent agent. Calling
/// it more than once is safe.
///
/// Close on every path, error paths included. Dropping the session instead
/// leaves the work to the Lua garbage collector, which may never run while
/// the VM sits idle, and the subagent's event relay stays alive until it does.
///
/// Close cancels a running prompt before waiting to flush its history. That
/// prompt returns `"session closed"` and any partial text.
///
/// {result} tells headless clients how the subagent ended and what it found.
/// On an error the subagent's tab ends on `reason`, so leave out what its
/// transcript already shows. Without one it ends on `llm_output`.
///
/// @param result table? `{ llm_output, is_error, reason? }`, the shape a tool handler returns, plus the reason.
/// @return
#[lua_fn]
async fn close(_lua: Lua, this: UserDataRef<LuaSession>, result: Option<Table>) -> LuaResult<()> {
    if let Some(table) = result {
        let text = table.opt::<String>("llm_output")?.unwrap_or_default();
        let result = if table.opt_bool("is_error") == Some(true) {
            Err(text)
        } else {
            Ok(text)
        };
        let reason = table.opt::<String>("reason")?;
        this.cancellation.control.report(result, reason);
    }
    this.cancellation.close();
    let finished = this.finish();
    drop(this);
    finished.await.map_err(mlua::Error::external)
}

/// The task id of this session. A session opened by chat session id goes by
/// this id in `maki.task.list()` and the `"TaskStopped"` event, so a plugin
/// can tell which of those are its own.
///
/// @return (string) Session task id.
#[lua_fn]
fn id(_lua: &Lua, this: &LuaSession) -> LuaResult<String> {
    Ok(this.cancellation.ui_id.clone())
}

lua_class! {
    /// A subagent session with its own conversation history.
    ///
    /// Create one with `maki.agent.session()`, then send messages with
    /// `:prompt()`. The session remembers previous turns, so you can have
    /// a multi-step conversation. `:send()` nudges a prompt that is still
    /// running.
    ///
    /// Always call `:close()` when you are done, on error paths too. The
    /// garbage collector is a fallback that may never run while the VM sits
    /// idle, so a session you only drop can stay open for the rest of the run.
    "maki.agent.Session" => LuaSession, SESSION_DOCS [prompt, send, checkpoint, save_to, close, id]
}

/// Weak Lua ref avoids a reference cycle when the session is stored in userdata.
fn call_local_tool(
    weak: &mlua::WeakLua,
    f: &Function,
    input: &JsonValue,
) -> Result<String, String> {
    let lua = weak.try_upgrade().ok_or("Lua runtime shut down")?;
    let arg = json_to_lua(&lua, input).map_err(|e| e.to_string())?;
    let values = f.call::<mlua::MultiValue>(arg).map_err(|e| e.to_string())?;
    lua_tool_result(values)
}

#[cfg(test)]
mod tests {
    const CHILD_TAKES_ITS_ENTRY: &str =
        "a child with no level takes the entry for its own model, under the parent ceiling";
    const CHILD_PARENT_SPEC: &str = "llama-cpp/other";
    const SAME_MODEL_INHERITS: &str =
        "a child on the parent's own model inherits, so a picked level is not dropped";
    use arc_swap::ArcSwap;
    use futures::FutureExt;
    use futures::future::select;
    use maki_agent::agent::publish_live_history;
    use maki_agent::mcp::test_support::stub_session;
    use maki_agent::prompt::{PromptId, ResolvedPrompts, Slot, SlotEntry};
    use maki_agent::tools::test_support::{mock_tool, stub_ctx_with, stub_seed};
    use maki_agent::tools::{ToolAudience, ToolSource};
    use maki_agent::{
        BackgroundNotice, Cutter, DoneReason, MovedTrigger, SessionMailbox, SharedBuf,
        SharedMessages, SnapshotSpan, SpanStyle, TaskEnd, ToolDeferral, ToolOutput, ToolStartEvent,
        TurnCompleteEvent,
    };
    use maki_config::ToolKey;
    use maki_providers::model::ThinkingSupport;
    use maki_providers::provider::{BoxFuture, Provider};
    use maki_providers::{
        AgentError, ContentBlock, FactSource, Message, ModelInfo, ProviderEvent, Role, StopReason,
        StreamResponse, TokenUsage,
    };
    use maki_storage::frame::{FactsUpdate, PlanChange, PromptFacts};
    use maki_storage::id::SessionRef;
    use maki_storage::sessions::{Effort, SessionTools};
    use mlua::AnyUserData;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::iter;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{Sender, channel};
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::time::timeout;

    use super::*;
    use crate::api::card::{DETAIL_GUTTER, OutputTail, STATS_MARK, STYLE_TOOL, TEXT_MARK};
    use crate::api::session::NOT_LIVE_ERR;
    use crate::api::task::create_task_table;
    use crate::api::ui::buf::click_fn;
    use crate::background::{NO_RUNNING_SUBAGENT, NONE_RUNNING};
    use crate::runtime::{TaskCell, TaskScope};

    const PLUGIN: &str = "monitor";
    const SESSION_PROMPT: &str = "work until closed";
    const PARTIAL_TEXT: &str = "partial response";
    const TOOL_OUTPUT: &str = "auth lives in src/auth.rs";
    const FAILURE_REASON: &str = "the model gave up";
    const SESSION_TIMEOUT: Duration = Duration::from_secs(5);
    const CLOSE_SESSION: &str = "function(sess) sess:close() end";
    const CHECKPOINT_FILE: &str = "toolu_1.json";
    const THINKING_BUDGET: u32 = 2048;
    const CALL_ID: &str = "toolu_call";
    const CALL_TOOL: &str = "task";
    const CALL_PLUGIN: &str = "batch";
    const REQUEST_ID: &str = "toolu_ask";
    const ASKING_TOOL: &str = "bash";
    const CALL_SUMMARY: &str = "cargo test -p maki-lua";
    const FIRST_REPLY: &str = "The build runs in the background.";
    const WOKEN_REPLY: &str = "The build passed.";
    const WHOLE_ANSWER: &str = "The bug is in auth.rs, line 7.";
    const SUMMARY: &str = "They looked for a bug.";
    const MOVED_CALL_ID: &str = "toolu_moved";
    const NOTICE_TEXT: &str = "Background bash toolu_moved (cargo build) finished:\n\nok";
    const SENT_MESSAGE: &str = "Wrap up now.";
    const UNKNOWN_TASK_ID: &str = "toolu_unknown";
    const PEEK_CALL_ID: &str = "toolu_peek";
    const PEEK_TEXTS: &str = "
        local messages, err = task.messages(ctx, id, { last = last })
        if not messages then return nil, err end
        local texts = {}
        for i, message in ipairs(messages) do
            texts[i] = message.content[1].text
        end
        return texts
    ";
    const HINTED_TOOL: &str = "hinted_tool";
    const OTHER_TOOL: &str = "other_tool";
    const TOOL_HINT: &str = "Call hinted_tool first.";
    const SESSION_SPEC: &str = "anthropic/claude-sonnet-4-20250514";
    const ASSIGNED_SPEC: &str = "zai/glm-5";
    const CAPPED_WINDOW: u32 = 128_000;
    const CAP_KEPT: &str = "a child on the parent's model keeps its session cap";
    // Malformed on purpose: an unknown slug would warm the catalog, which
    // fetches models.dev.
    const STALE_SPEC: &str = "removed-model";
    const FORK_SPEC: &str = "anthropic/claude-opus-5";
    const FORK_SYSTEM: &str = "You port the store to sqlite.";
    const FORK_QUESTION: &str = "Why sqlite?";
    const FORK_CWD: &str = "/origin";
    const FORK_PLAN: &str = "/plans/fork.md";
    const FORK_SIGNATURE: &str = "bound-to-the-origin";
    const MAIN_ONLY_TOOL: &str = "fork_main_only";
    const SHARED_TOOL: &str = "fork_shared";
    const EXTRA_TOOL: &str = "extra";
    const EARLY_MCP: (&str, &str) = ("stub.early", "connected before the first message");
    const LATE_MCP: (&str, &str) = ("stub.late", "connected after it");
    const LATE_MCP_WIRE: &str = "stub__late";

    /// Every model resolution reads the installed settings, so a test that
    /// installs one has to put the empty table back.
    struct RestoreModelSettings;

    impl Drop for RestoreModelSettings {
        fn drop(&mut self) {
            maki_config::install_model_settings(None, std::collections::BTreeMap::new());
        }
    }

    /// A level the plugin left out starts from what `provider.models` pins for
    /// the child's model, so a cheap model is not stuck at the parent's level.
    #[test]
    fn a_child_with_no_level_takes_its_own_models_entry() {
        let _restore = RestoreModelSettings;
        maki_config::install_model_settings(
            None,
            std::collections::BTreeMap::from([(
                "llama-cpp/default".to_string(),
                maki_config::ModelDefaults {
                    thinking: Some(maki_storage::sessions::StoredThinking::Effort {
                        level: Effort::High,
                    }),
                    context_window: None,
                },
            )]),
        );
        let mut model = Model::from_spec("llama-cpp/default").unwrap();
        model.thinking_override = Some(ThinkingSupport::Yes);
        let parent = |level| RequestOptions {
            thinking: ThinkingConfig::Effort(level),
            ..Default::default()
        };

        assert_eq!(
            session_opts(None, None, parent(Effort::Max), CHILD_PARENT_SPEC, &model).thinking,
            ThinkingConfig::Effort(Effort::High),
            "{CHILD_TAKES_ITS_ENTRY}"
        );
        assert_eq!(
            session_opts(
                Some(ThinkingConfig::Effort(Effort::Medium)),
                None,
                parent(Effort::Max),
                CHILD_PARENT_SPEC,
                &model
            )
            .thinking,
            ThinkingConfig::Effort(Effort::Medium),
            "{CHILD_TAKES_ITS_ENTRY}"
        );
        assert_eq!(
            session_opts(None, None, parent(Effort::Low), CHILD_PARENT_SPEC, &model).thinking,
            ThinkingConfig::Effort(Effort::Low),
            "{CHILD_TAKES_ITS_ENTRY}"
        );
        // A child on the parent's own model inherits rather than taking the
        // entry, so a level the user raised the parent to reaches it.
        assert_eq!(
            session_opts(None, None, parent(Effort::Max), "llama-cpp/default", &model).thinking,
            ThinkingConfig::Effort(Effort::Max),
            "{SAME_MODEL_INHERITS}"
        );
    }

    #[test_case(ThinkingConfig::Effort(Effort::Low), json!({"adaptive": {"enable_thinking": true}}), ThinkingConfig::Adaptive, ThinkingConfig::Effort(Effort::Low) ; "toggle_keeps_ancestor_effort_ceiling")]
    #[test_case(ThinkingConfig::Adaptive, json!({"adaptive": {"enable_thinking": true}}), ThinkingConfig::Adaptive, ThinkingConfig::Effort(Effort::Max) ; "explicit_adaptive_stays_unbounded")]
    #[test_case(ThinkingConfig::Budget(THINKING_BUDGET), json!({"adaptive": {"enable_thinking": true}}), ThinkingConfig::Budget(THINKING_BUDGET), ThinkingConfig::Budget(THINKING_BUDGET) ; "toggle_keeps_ancestor_numeric_ceiling")]
    #[test_case(ThinkingConfig::Budget(THINKING_BUDGET), json!({"max": {"reasoning_effort": "xhigh"}}), ThinkingConfig::Effort(Effort::Max), ThinkingConfig::Budget(THINKING_BUDGET) ; "native_budget_display_keeps_ancestor_numeric_ceiling")]
    #[test_case(ThinkingConfig::Effort(Effort::Low), json!({"max": {"reasoning_effort": "xhigh"}}), ThinkingConfig::Effort(Effort::Max), ThinkingConfig::Effort(Effort::Low) ; "snapping_up_does_not_raise_ancestor_ceiling")]
    #[test_case(ThinkingConfig::Effort(Effort::High), json!({"low": {"reasoning_effort": "low"}}), ThinkingConfig::Effort(Effort::Low), ThinkingConfig::Effort(Effort::High) ; "snapping_down_keeps_ancestor_intent")]
    fn native_thinking_display_preserves_nested_delegation_ceiling(
        parent: ThinkingConfig,
        fields: JsonValue,
        shown: ThinkingConfig,
        expected_grandchild: ThinkingConfig,
    ) {
        let mut model = Model::from_spec("llama-cpp/default").unwrap();
        model.thinking_override = Some(ThinkingSupport::Yes);
        let mut intermediate = model.clone();
        intermediate.thinking_fields = Some(Box::new(serde_json::from_value(fields).unwrap()));
        let root = RequestOptions {
            thinking: parent,
            ..Default::default()
        };

        for requested in [None, Some(ThinkingConfig::Adaptive)] {
            let child = session_opts(requested, None, root, "llama-cpp/default", &intermediate);
            assert_eq!(child.thinking, parent);
            assert_eq!(child.thinking.shown(&intermediate), shown);
            let grandchild = session_opts(
                Some(ThinkingConfig::Effort(Effort::Max)),
                None,
                child,
                "llama-cpp/default",
                &model,
            );
            assert_eq!(grandchild.thinking, expected_grandchild);
        }
    }

    struct PendingProvider(UnboundedSender<()>);

    impl Provider for PendingProvider {
        fn stream_message<'a>(
            &'a self,
            _model: &'a Model,
            _messages: &'a [Message],
            _system: &'a str,
            _tools: &'a JsonValue,
            events: &'a UnboundedSender<ProviderEvent>,
            _opts: RequestOptions,
            _session_id: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                events
                    .send(ProviderEvent::TextDelta {
                        text: PARTIAL_TEXT.into(),
                    })
                    .unwrap();
                self.0.send(()).unwrap();
                std::future::pending().await
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    async fn native_session(lua: &Lua, ctx: &ToolContext) -> AnyUserData {
        session_with(lua, ctx, lua.create_table().unwrap()).await
    }

    async fn session_with(lua: &Lua, ctx: &ToolContext, opts: Table) -> AnyUserData {
        lua.set_app_data(Arc::clone(ToolRegistry::global_arc()));
        let ctx = lua.create_userdata(LuaCtx::handler(ctx)).unwrap();
        let (session, error) = session(
            lua.clone(),
            Arc::from(PLUGIN),
            PluginPermissions::trusted(),
            LuaEither::Left(ctx.borrow().unwrap()),
            Some(opts),
        )
        .await
        .unwrap();
        assert!(error.is_none(), "{error:?}");
        session.unwrap()
    }

    /// The task plugin names the parent's spec even when the child runs the
    /// parent's own model, so re-resolving that spec would drop the session cap.
    #[tokio::test]
    async fn a_child_named_with_the_parent_model_keeps_the_session_cap() {
        let lua = Lua::new();
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        let mut capped = (*ctx.model).clone();
        capped.context_window = CAPPED_WINDOW;
        capped.sources.context_window = FactSource::Session;
        ctx.model = Arc::new(capped.clone());

        let opts = lua.create_table().unwrap();
        opts.set("model_spec", capped.spec()).unwrap();
        lua.set_app_data(Arc::clone(ToolRegistry::global_arc()));
        let ctx = lua.create_userdata(LuaCtx::handler(&ctx)).unwrap();
        let (session, error) = session(
            lua.clone(),
            Arc::from(PLUGIN),
            PluginPermissions::trusted(),
            LuaEither::Left(ctx.borrow().unwrap()),
            Some(opts),
        )
        .await
        .unwrap();
        assert!(error.is_none(), "{error:?}");

        let sess = session.unwrap();
        let model = {
            let state = sess.borrow::<LuaSession>().unwrap();
            state.inner.lock().await.run.params.model.clone()
        };
        assert_eq!(model.context_window, CAPPED_WINDOW, "{CAP_KEPT}");
        assert_eq!(
            model.sources.context_window,
            FactSource::Session,
            "{CAP_KEPT}"
        );

        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();
    }

    #[test_case(false ; "close")]
    #[test_case(true ; "dispose")]
    #[tokio::test]
    async fn closing_a_session_leaves_its_siblings_running(dispose: bool) {
        let lua = Lua::new();
        let ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        let first = native_session(&lua, &ctx).await;
        let sibling = native_session(&lua, &ctx).await;
        if dispose {
            drop(first.take::<LuaSession>().unwrap());
        } else {
            close(lua.clone(), first.borrow().unwrap(), None)
                .await
                .unwrap();
            close(lua.clone(), first.borrow().unwrap(), None)
                .await
                .unwrap();
        }
        let replacement = native_session(&lua, &ctx).await;
        if !dispose {
            close(lua.clone(), first.borrow().unwrap(), None)
                .await
                .unwrap();
        }
        for session in [sibling, replacement] {
            assert!(!session_cancelled(&session));
            close(lua.clone(), session.borrow().unwrap(), None)
                .await
                .unwrap();
        }
    }

    /// A plugin only knows a subagent by the task id its events carry, so that
    /// is what `maki.session.notify` takes.
    #[tokio::test]
    async fn notify_reaches_a_subagent_by_its_task_id() {
        let lua = Lua::new();
        let parent = MakiId::generate();
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        ctx.session_id = Some(SessionRef::from(parent));
        let sess = native_session(&lua, &ctx).await;
        let mailbox = sess
            .borrow::<LuaSession>()
            .unwrap()
            .cancellation
            .mailbox
            .clone();

        SessionMailbox::notify_task(parent, PARENT_ID, NUDGE.into(), None, true).unwrap();

        assert!(mailbox.claim_wake());
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();
        assert!(SessionMailbox::notify_task(parent, PARENT_ID, NUDGE.into(), None, true).is_err());
    }

    #[test_case(None, Ok(TOOL_OUTPUT.into()) ; "answer")]
    #[test_case(Some(true), Err(TOOL_OUTPUT.into()) ; "error")]
    #[tokio::test]
    async fn close_reports_the_tool_result_to_the_host(
        is_error: Option<bool>,
        expected: Result<String, String>,
    ) {
        let lua = Lua::new();
        let ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        let sess = native_session(&lua, &ctx).await;
        let result = lua.create_table().unwrap();
        result.set("llm_output", TOOL_OUTPUT).unwrap();
        result.set("is_error", is_error).unwrap();
        result.set("reason", FAILURE_REASON).unwrap();

        close(lua.clone(), sess.borrow().unwrap(), Some(result))
            .await
            .unwrap();

        let sess = sess.borrow::<LuaSession>().unwrap();
        let control = &sess.cancellation.control;
        let reason = expected.is_err().then(|| FAILURE_REASON.to_owned());
        assert_eq!(control.failure(), reason);
        assert_eq!(control.result(), Some(expected));
    }

    #[tokio::test]
    async fn a_close_dropped_mid_wait_still_hands_the_history_upstream() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join(CHECKPOINT_FILE).display().to_string();
        let lua = Lua::new();
        let (event_tx, mut events) = unbounded_channel();
        let event_tx = EventSender::new(event_tx, RUN_ID);
        let ctx = stub_ctx_with(&AgentMode::Build, Some(&event_tx), Some(PARENT_ID));
        let sess = native_session(&lua, &ctx).await;
        let (saved, error) = save_to(lua.clone(), sess.borrow().unwrap(), path.clone())
            .await
            .unwrap();
        assert_eq!(saved, Some(true), "{error:?}");

        drop(close(lua.clone(), sess.borrow().unwrap(), None).now_or_never());
        timeout(SESSION_TIMEOUT, async {
            while !matches!(
                events.recv().await.unwrap().event,
                AgentEvent::SubagentHistory { .. }
            ) {}
        })
        .await
        .expect("the dropped close left the history behind");

        let (saved, error) = save_to(lua.clone(), sess.borrow().unwrap(), path)
            .await
            .unwrap();
        assert_eq!(saved, None);
        assert_eq!(error, Some(EndReason::Closed.to_string()));
    }

    #[test]
    fn only_receipts_nothing_settled_count_as_unsettled() {
        let mailbox = SessionMailbox::register(MakiId::generate());
        mailbox.track(CALL_ID);
        mailbox.settle(CALL_ID, Some(moved_call_notice(false)));
        let mut history = vec![Message {
            receipts: vec![CALL_ID.into(), MOVED_CALL_ID.into()],
            ..Default::default()
        }];
        history.extend(mailbox.drain());

        assert_eq!(unsettled_receipts(&history), [MOVED_CALL_ID]);
    }

    #[test_case(false ; "close_during_prompt")]
    #[test_case(true ; "dispose_during_prompt")]
    #[tokio::test]
    async fn session_close_does_not_wait_for_the_prompt_lock(dispose: bool) {
        let lua = Lua::new();
        let (started_tx, mut started_rx) = unbounded_channel();
        let (event_tx, mut events) = unbounded_channel();
        let event_tx = EventSender::new(event_tx, RUN_ID);
        let mut ctx = stub_ctx_with(&AgentMode::Build, Some(&event_tx), Some(PARENT_ID));
        ctx.provider = Arc::new(PendingProvider(started_tx));
        timeout(SESSION_TIMEOUT, async {
                let sess = native_session(&lua, &ctx).await;
                let (result, ()) = futures::future::join(
                    prompt(
                        lua.clone(),
                        sess.borrow().unwrap(),
                        SESSION_PROMPT.into(),
                        None,
                    ),
                    async {
                        started_rx.recv().await.unwrap();
                        if dispose {
                            drop(sess.take::<LuaSession>().unwrap());
                        } else {
                            let close: Function = lua.load(CLOSE_SESSION).eval().unwrap();
                            close.call_async::<()>(sess.clone()).await.unwrap();
                            close.call_async::<()>(sess.clone()).await.unwrap();
                        }
                    },
                )
                .await;
                let closed = EndReason::Closed.to_string();
                let (partial, error) = result.unwrap();
                assert_eq!(error.as_ref(), Some(&closed));
                assert!(
                    partial
                        .unwrap()
                        .get::<String>("text")
                        .unwrap()
                        .starts_with(PARTIAL_TEXT)
                );
                if !dispose {
                    let (_, error) =
                        prompt(lua.clone(), sess.borrow().unwrap(), SESSION_PROMPT.into(), None)
                            .await
                            .unwrap();
                    assert_eq!(error.as_ref(), Some(&closed));
                    let (_, error) =
                        send(&lua, &sess.borrow().unwrap(), SESSION_PROMPT.into(), None).unwrap();
                    assert_eq!(error.as_ref(), Some(&closed));
                    assert!(started_rx.is_empty());
                }
                loop {
                    if let AgentEvent::SubagentHistory {
                        tool_use_id,
                        messages,
                    } = events.recv().await.unwrap().event
                    {
                        assert_eq!(tool_use_id, PARENT_ID);
                        assert!(messages.iter().any(|message| {
                            matches!(message.role, Role::Assistant)
                                && message.content.iter().any(|block| {
                                    matches!(block, ContentBlock::Text { text } if text.starts_with(PARTIAL_TEXT))
                                })
                        }));
                        break;
                    }
                }
                assert!(
                    !iter::from_fn(|| events.try_recv().ok())
                        .any(|event| matches!(event.event, AgentEvent::SubagentHistory { .. }))
                );
            })
        .await
        .expect("session close waited for the active prompt");
    }

    use crate::runtime::SpawnedTasks;
    use maki_agent::tools::ToolRegistry;

    const CHILD_REQUEST: &str = "Analyse the supplied evidence.";
    const CHILD_SYSTEM: &str = "You analyse evidence.\n{{instructions}}";
    const CHILD_INSTRUCTIONS: &str = "Keep {{identity}} literal.";
    const CHILD_RESPONSE: &str = "Analysis complete.";

    struct PromptRecorder(Sender<String>);

    impl Provider for PromptRecorder {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            _: &'a [Message],
            system: &'a str,
            _: &'a JsonValue,
            _: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                self.0.send(system.to_owned()).unwrap();
                Ok(StreamResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::Text {
                            text: CHILD_RESPONSE.into(),
                        }],
                        ..Default::default()
                    },
                    stop_reason: Some(StopReason::EndTurn),
                    ..Default::default()
                })
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    #[test_case(&[], None, true ; "tool_enabled")]
    #[test_case(&[HINTED_TOOL], None, false ; "tool_disabled")]
    #[test_case(&[], Some(&[HINTED_TOOL]), true ; "tool_sent")]
    #[test_case(&[], Some(&[OTHER_TOOL]), false ; "tool_left_out_of_the_sent_array")]
    #[tokio::test]
    async fn subagent_prompt_drops_hints_of_tools_it_does_not_get(
        disabled: &[&str],
        sent: Option<&[&str]>,
        hinted: bool,
    ) {
        let lua = Lua::new();
        let registry = ToolRegistry::new();
        let source = ToolSource {
            plugin: PLUGIN.into(),
        };
        registry
            .register(mock_tool(HINTED_TOOL, ToolAudience::all()), source)
            .unwrap();
        lua.set_app_data(Arc::new(registry));
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        ctx.config.disabled_tools = disabled.iter().map(|name| (*name).to_owned()).collect();
        let mut prompts = ResolvedPrompts::default();
        let entry = SlotEntry {
            plugin: PLUGIN.into(),
            content: TOOL_HINT.into(),
        };
        prompts.insert(PromptId::Research, Slot::ToolUsage, entry);
        ctx.prompt_slots = Arc::new(prompts);

        let ctx = lua.create_userdata(LuaCtx::handler(&ctx)).unwrap();
        let opts = lua.create_table().unwrap();
        opts.set("prompt_id", "research").unwrap();
        if let Some(names) = sent {
            let defs: Vec<JsonValue> = names.iter().map(|name| json!({ "name": name })).collect();
            opts.set("tools", json_to_lua(&lua, &json!(defs)).unwrap())
                .unwrap();
        }
        let (system, error) = system_prompt(lua.clone(), ctx.borrow().unwrap(), opts)
            .await
            .unwrap();

        assert!(error.is_none(), "{error:?}");
        assert_eq!(system.unwrap().contains(TOOL_HINT), hinted);
    }

    #[test_case("research", PromptId::Research ; "research_child")]
    #[test_case("general", PromptId::General ; "general_child")]
    #[tokio::test]
    async fn child_session_receives_the_parent_prompt_policy(name: &str, id: PromptId) {
        let lua = Lua::new();
        lua.set_app_data(SpawnedTasks::default());
        lua.set_app_data(Arc::new(ToolRegistry::new()));
        let (sent, requests) = channel();
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        ctx.provider = Arc::new(PromptRecorder(sent));
        let mut prompts = ResolvedPrompts::default();
        prompts.set_template(id, CHILD_SYSTEM.into());
        ctx.prompt_slots = Arc::new(prompts);
        let ctx = lua.create_userdata(LuaCtx::handler(&ctx)).unwrap();
        let opts = lua.create_table().unwrap();
        opts.set("prompt_id", name).unwrap();
        opts.set("instructions", CHILD_INSTRUCTIONS).unwrap();
        let (system, error) = system_prompt(lua.clone(), ctx.borrow().unwrap(), opts)
            .await
            .unwrap();
        assert!(error.is_none(), "{error:?}");
        let opts = lua.create_table().unwrap();
        opts.set("system", system.unwrap()).unwrap();
        let (sess, error) = session(
            lua.clone(),
            Arc::from("test"),
            PluginPermissions::trusted(),
            LuaEither::Left(ctx.borrow().unwrap()),
            Some(opts),
        )
        .await
        .unwrap();
        assert!(error.is_none(), "{error:?}");
        let sess = sess.unwrap();
        let (_, error) = prompt(
            lua.clone(),
            sess.borrow().unwrap(),
            CHILD_REQUEST.into(),
            None,
        )
        .await
        .unwrap();
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();
        assert!(error.is_none(), "{error:?}");
        assert_eq!(
            requests.recv().unwrap(),
            format!("You analyse evidence.\n{CHILD_INSTRUCTIONS}")
        );
    }

    const NUDGE: &str = "new finding, hurry up";
    const INTERRUPT_OPEN: &str = "<parent-interrupt>";
    const HANG_TOOL: &str = "hang";
    const HANG_CALL_ID: &str = "toolu_hang";
    const ONE_CALL_PER_ID: &str = "an id names one call of the session, its subagents included";
    const TOOL_CUT: &str = "cut short";

    /// Hands the texts of each request's closing user messages to the test,
    /// then holds the reply until the test lets it go.
    struct GatedProvider {
        requests: UnboundedSender<Vec<String>>,
        release: AsyncMutex<UnboundedReceiver<()>>,
    }

    impl Provider for GatedProvider {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            messages: &'a [Message],
            _: &'a str,
            _: &'a JsonValue,
            _: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                let mut user_turn: Vec<String> = messages
                    .iter()
                    .rev()
                    .take_while(|m| matches!(m.role, Role::User))
                    .filter_map(|m| m.first_text_content().map(str::to_owned))
                    .collect();
                user_turn.reverse();
                self.requests.send(user_turn).unwrap();
                self.release.lock().await.recv().await.unwrap();
                Ok(StreamResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::Text {
                            text: CHILD_RESPONSE.into(),
                        }],
                        ..Default::default()
                    },
                    stop_reason: Some(StopReason::EndTurn),
                    ..Default::default()
                })
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    /// A nudge sent ahead of a prompt rides in its first request, in front of
    /// it. One sent mid-prompt waits for the turn boundary and lands as a user
    /// interrupt in the next request. Either way the tab hears it through the
    /// same event a message typed there would raise.
    #[test_case(false ; "before_prompt")]
    #[test_case(true ; "while_prompt_runs")]
    #[tokio::test]
    async fn send_reaches_the_child(mid_prompt: bool) {
        let lua = Lua::new();
        let (requests_tx, mut requests) = unbounded_channel();
        let (release, release_rx) = unbounded_channel();
        let (event_tx, mut events) = unbounded_channel();
        let event_tx = EventSender::new(event_tx, RUN_ID);
        let mut ctx = stub_ctx_with(&AgentMode::Build, Some(&event_tx), Some(PARENT_ID));
        ctx.provider = Arc::new(GatedProvider {
            requests: requests_tx,
            release: AsyncMutex::new(release_rx),
        });
        let nudge = |sess: &AnyUserData| {
            let sent = send(&lua, &sess.borrow().unwrap(), NUDGE.into(), None).unwrap();
            assert_eq!(sent, (Some(true), None));
        };
        let run = async {
            let sess = native_session(&lua, &ctx).await;
            if !mid_prompt {
                nudge(&sess);
            }
            let (result, requests_seen) = futures::future::join(
                prompt(
                    lua.clone(),
                    sess.borrow().unwrap(),
                    SESSION_PROMPT.into(),
                    None,
                ),
                async {
                    let mut seen = vec![requests.recv().await.unwrap()];
                    if mid_prompt {
                        nudge(&sess);
                        release.send(()).unwrap();
                        seen.push(requests.recv().await.unwrap());
                    }
                    release.send(()).unwrap();
                    seen
                },
            )
            .await;
            close(lua.clone(), sess.borrow().unwrap(), None)
                .await
                .unwrap();
            assert!(result.unwrap().1.is_none());
            if mid_prompt {
                assert_eq!(requests_seen[0], [SESSION_PROMPT]);
                let [interrupt] = &requests_seen[1][..] else {
                    panic!("the interrupt should land alone: {requests_seen:?}");
                };
                assert!(interrupt.starts_with(INTERRUPT_OPEN) && interrupt.contains(NUDGE));
            } else {
                assert_eq!(requests_seen, [[NUDGE, SESSION_PROMPT]]);
            }
        };
        timeout(SESSION_TIMEOUT, run)
            .await
            .expect("the prompt never finished");
        assert!(requests.is_empty());
        assert!(iter::from_fn(|| events.try_recv().ok()).any(|envelope| {
            matches!(&envelope.event, AgentEvent::QueueItemConsumed { text, .. } if text == NUDGE)
                && envelope
                    .subagent
                    .is_some_and(|info| info.parent_tool_use_id == PARENT_ID)
        }));
    }

    /// The first request calls {HANG_TOOL}, every later one answers.
    struct HangingToolProvider {
        requests: Sender<Vec<Message>>,
    }

    impl Provider for HangingToolProvider {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            messages: &'a [Message],
            _: &'a str,
            _: &'a JsonValue,
            _: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                self.requests.send(messages.to_vec()).unwrap();
                let first = !messages.iter().any(|m| matches!(m.role, Role::Assistant));
                let content = if first {
                    vec![ContentBlock::tool_use(HANG_CALL_ID, HANG_TOOL, json!({}))]
                } else {
                    vec![ContentBlock::Text {
                        text: CHILD_RESPONSE.into(),
                    }]
                };
                Ok(StreamResponse {
                    message: Message {
                        role: Role::Assistant,
                        content,
                        ..Default::default()
                    },
                    stop_reason: Some(StopReason::EndTurn),
                    ..Default::default()
                })
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn hang_tool(started: UnboundedSender<()>) -> LocalTool {
        maki_agent::tools::local_tool(ToolAudience::all(), move |_, ctx| {
            let started = started.clone();
            Box::pin(async move {
                started.send(()).unwrap();
                ctx.cancel.cancelled().await;
                Err(TOOL_CUT.into())
            })
        })
    }

    /// The model must never see a tool call without its result, so the call
    /// the interrupt cancelled still gets one before the marker and the
    /// message. Then the same prompt answers.
    #[tokio::test]
    async fn an_interrupting_send_cuts_a_running_tool_and_the_prompt_goes_on() {
        let lua = Lua::new();
        let (started_tx, mut started) = unbounded_channel();
        let (requests_tx, requests) = channel();
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        ctx.provider = Arc::new(HangingToolProvider {
            requests: requests_tx,
        });
        let sess = native_session(&lua, &ctx).await;
        sess.borrow::<LuaSession>()
            .unwrap()
            .inner
            .lock()
            .await
            .run
            .local_tools = Arc::new(HashMap::from([(
            HANG_TOOL.to_owned(),
            hang_tool(started_tx),
        )]));

        let (result, ()) = futures::future::join(prompt_text(&lua, &sess), async {
            started.recv().await.unwrap();
            let opts = lua.create_table_from([(INTERRUPT_OPT, true)]).unwrap();
            let sent = send(&lua, &sess.borrow().unwrap(), NUDGE.into(), Some(opts)).unwrap();
            assert_eq!(sent, (Some(true), None));
        })
        .await;
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();

        assert_eq!(result, (Some(CHILD_RESPONSE.to_owned()), None));
        let [first, second] = &requests.try_iter().collect::<Vec<_>>()[..] else {
            panic!("expected the cut request and the one after it");
        };
        assert!(second.starts_with(first), "earlier messages were edited");
        let answered: Vec<_> = second
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|b| match b {
                ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(answered, [HANG_CALL_ID]);
        let appended = texts(&second[first.len()..]);
        let [marker, interrupt] = appended[..] else {
            panic!("expected the marker and the interrupt, got {appended:?}");
        };
        assert_eq!(marker, Cutter::Parent.cancel_marker());
        assert!(interrupt.starts_with(INTERRUPT_OPEN) && interrupt.contains(NUDGE));
    }

    fn call(src: &str, input: JsonValue) -> Result<String, String> {
        let lua = Lua::new();
        let f: Function = lua.load(src).eval().unwrap();
        call_local_tool(&lua.weak(), &f, &input)
    }

    #[test]
    fn local_tool_handler_result_conventions() {
        let input = json!({"x": "1"});
        assert_eq!(
            call("function(v) return 'ok:' .. v.x end", input.clone()),
            Ok("ok:1".into())
        );
        assert_eq!(
            call("function() return nil, 'bad' end", input.clone()),
            Err("bad".into())
        );
        assert_eq!(
            call("function() end", input.clone()),
            Err(crate::api::util::convert::NIL_TOOL_RESULT_ERR.into())
        );
        let raised = call("function() error('boom') end", input.clone()).unwrap_err();
        assert!(raised.contains("boom"), "got: {raised}");
        let wrong = call("function() return 42 end", input).unwrap_err();
        assert!(wrong.contains("expected string"), "got: {wrong}");
    }

    #[tokio::test]
    async fn ctx_less_session_needs_a_task_and_a_live_session() {
        let lua = Lua::new();
        let agent =
            create_agent_table(&lua, Arc::from(PLUGIN), PluginPermissions::trusted()).unwrap();
        lua.globals().set("agent", agent).unwrap();
        let session = MakiId::generate();
        lua.globals().set("sid", session.to_string()).unwrap();
        let open = || {
            lua.load("return select(2, agent.session({ session = sid }))")
                .eval_async::<Option<String>>()
        };
        let task = TaskScope::new(&lua, TaskCell::new(CancelToken::none(), None, None));

        assert_eq!(open().await.unwrap().as_deref(), Some(TASK_REQUIRED_ERR));
        assert_eq!(
            task.scope_future(open()).await.unwrap(),
            Some(not_live(session))
        );
    }

    const RUN_ID: u64 = 7;
    const PARENT_ID: &str = "task-1";
    const IGNORED_ERROR: &str = "handled by the session caller";
    const UNSTAMPED: &str = "what a task says names the session it is from";
    const NESTED_ID: &str = "session-nested";
    const DONE_USAGE: TokenUsage = tokens(150, 30);
    const SESSION_MODEL: &str = "test-model";
    const NESTED_MODEL: &str = "nested-model";

    const fn tokens(input: u64, output: u64) -> TokenUsage {
        TokenUsage {
            input,
            output,
            cache_creation: 0,
            cache_read: 0,
            cost: None,
        }
    }

    fn turn(model: &str, usage: TokenUsage, cost: f64) -> AgentEvent {
        AgentEvent::TurnComplete(Box::new(TurnCompleteEvent {
            message: Message::default(),
            usage,
            model: model.into(),
            provider: Default::default(),
            cost: Some(cost),
            subsidised_list_cost: None,
            context_size: None,
            context_window: 0,
            stop_reason: None,
            duration_ms: 0,
            ttft_ms: None,
        }))
    }

    fn subagent_info() -> Arc<OnceLock<SubagentInfo>> {
        let info = Arc::new(OnceLock::new());
        info.set(SubagentInfo {
            parent_tool_use_id: PARENT_ID.into(),
            name: "research".into(),
            prompt: None,
            model: None,
            opts: None,
            answer_tx: None,
            control: Arc::default(),
            parent_call: None,
            plugin: None,
        })
        .unwrap();
        info
    }

    fn run_end() -> [AgentEvent; 2] {
        [
            AgentEvent::Error {
                message: IGNORED_ERROR.into(),
                auth: false,
                totals: RunTotals::default(),
            },
            AgentEvent::Done {
                usage: DONE_USAGE,
                cost: None,
                list_cost: None,
                context_size: 0,
                context_window: 0,
                num_turns: 2,
                reason: DoneReason::EndTurn,
            },
        ]
    }

    /// Two turns, an error and the run's `Done`, then the guard drops. The
    /// first turn plays one handed up by a nested subagent, so it has to be
    /// reported under that subagent's model, not the session's.
    fn relayed_run() -> SessionEvents {
        let (guard, sub_events) = event_stream();
        let sub_tx = guard.sender(RUN_ID);
        let [error, done] = run_end();
        let events = [
            turn(NESTED_MODEL, tokens(100, 20), 0.25),
            turn(SESSION_MODEL, tokens(50, 10), 0.5),
            error,
            done,
        ];
        for event in events {
            sub_tx.send(event).unwrap();
        }
        drop(guard);
        sub_events
    }

    fn live_usages(rx: &mut UnboundedReceiver<ToolLive>) -> Vec<String> {
        iter::from_fn(|| rx.try_recv().ok())
            .map(|event| match event {
                ToolLive::Usage(usage) => usage,
                _ => panic!("relay must only publish usage"),
            })
            .collect()
    }

    fn event_names(events: &[AgentEvent]) -> Vec<String> {
        events
            .iter()
            .map(|event| {
                serde_json::to_value(event).unwrap()["type"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    fn parent_upstream() -> (Upstream, UnboundedReceiver<Envelope>) {
        let (parent_raw_tx, parent_rx) = unbounded_channel();
        let upstream = Upstream::Parent {
            tx: EventSender::new(parent_raw_tx, RUN_ID),
            adoption: None,
        };
        (upstream, parent_rx)
    }

    fn chat_upstream(watched: bool) -> (Upstream, UnboundedReceiver<Envelope>) {
        let (host_tx, host_rx) = unbounded_channel();
        let upstream = Upstream::Chat {
            host: Some(EventSender::new(host_tx, RUN_ID)),
            watched,
            registry: BackgroundTasks::default(),
            id: PARENT_ID.into(),
        };
        (upstream, host_rx)
    }

    fn permission_ask() -> AgentEvent {
        AgentEvent::PermissionRequest {
            id: REQUEST_ID.into(),
            tool: ToolKey::native(ASKING_TOOL),
            scopes: Vec::new(),
            reason: None,
        }
    }

    fn unattended_permission() -> String {
        TaggedAnswer::new(REQUEST_ID, PermissionAnswer::Unattended).encode()
    }

    #[derive(Clone, Copy)]
    enum ChatStream {
        Gone,
        Unwatched,
        Watched,
    }

    /// An ask parks its run until someone answers. The host raises every
    /// permission it can answer, and only a UI retries a lapsed login. The
    /// relay answers the rest in place of a user nobody can reach, so each ask
    /// is answered by exactly one of them.
    #[test_case(permission_ask, ChatStream::Gone, Some(unattended_permission()) ; "permission_without_a_stream")]
    #[test_case(permission_ask, ChatStream::Unwatched, None ; "permission_headless")]
    #[test_case(permission_ask, ChatStream::Watched, None ; "permission_in_a_ui")]
    #[test_case(|| AgentEvent::AuthRequired, ChatStream::Gone, Some(String::new()) ; "auth_without_a_stream")]
    #[test_case(|| AgentEvent::AuthRequired, ChatStream::Unwatched, Some(String::new()) ; "auth_headless")]
    #[test_case(|| AgentEvent::AuthRequired, ChatStream::Watched, None ; "auth_in_a_ui")]
    #[tokio::test]
    async fn an_ask_goes_up_or_is_answered_here_but_never_both(
        ask: fn() -> AgentEvent,
        stream: ChatStream,
        answered: Option<String>,
    ) {
        let (answer_tx, mut answer_rx) = unbounded_channel();
        let info = Arc::new(OnceLock::new());
        info.set(SubagentInfo {
            answer_tx: Some(answer_tx),
            ..subagent_info().get().unwrap().clone()
        })
        .unwrap();
        let (mut upstream, mut host_rx) = chat_upstream(matches!(stream, ChatStream::Watched));
        if let (ChatStream::Gone, Upstream::Chat { host, .. }) = (stream, &mut upstream) {
            *host = None;
        }
        let (guard, sub_events) = event_stream();
        guard.sender(RUN_ID).send(ask()).unwrap();
        drop(guard);

        relay_session_events(
            sub_events,
            upstream,
            info,
            watch::channel((0, SessionStats::default())).0,
            None,
            None,
            Arc::default(),
        )
        .await;

        let went_up = task_events(&mut host_rx)
            .iter()
            .any(|event| !matches!(event, AgentEvent::StreamClosed));
        assert_eq!(went_up, answered.is_none());
        assert_eq!(
            iter::from_fn(|| answer_rx.try_recv().ok()).collect::<Vec<_>>(),
            Vec::from_iter(answered)
        );
    }

    /// A session with no answer channel denies its own asks, so one it sends
    /// anyway reaches nobody who could answer it.
    #[tokio::test]
    async fn an_ask_nobody_can_answer_goes_nowhere() {
        let (upstream, mut host_rx) = chat_upstream(true);
        let (guard, sub_events) = event_stream();
        guard.sender(RUN_ID).send(permission_ask()).unwrap();
        drop(guard);

        relay_session_events(
            sub_events,
            upstream,
            subagent_info(),
            watch::channel((0, SessionStats::default())).0,
            None,
            None,
            Arc::default(),
        )
        .await;

        assert_eq!(event_names(&task_events(&mut host_rx)), ["stream_closed"]);
    }

    /// Dropping the guard is what ends the relay: a Lua tool context keeps a
    /// sender alive past the run, so disconnect never comes. `Done` and the
    /// close go on stamped, the close last, so a host ends the subagent's runs
    /// with their real outcome and learns of its end in order. An unstamped
    /// close would end the *parent's* stream at the first subagent. `Error`
    /// stays behind, since the tool result says it.
    #[tokio::test]
    async fn relay_to_parent_reports_each_turn_and_run_end_stamped() {
        let (upstream, mut parent_rx) = parent_upstream();
        let (done_tx, done_rx) = watch::channel((0, SessionStats::default()));
        let (live_tx, mut live_rx) = unbounded_channel();

        relay_session_events(
            relayed_run(),
            upstream,
            subagent_info(),
            done_tx,
            Some(live_tx),
            None,
            Arc::default(),
        )
        .await;

        let expected_live = [
            tokens(100, 20).format_total_cost(Some(0.25)),
            tokens(50, 10).format_total_cost(Some(0.75)),
        ];
        assert_eq!(live_usages(&mut live_rx), expected_live);
        assert_eq!(done_rx.borrow().1.turns, 2);

        let forwarded = iter::from_fn(|| parent_rx.try_recv().ok()).collect::<Vec<_>>();
        assert!(forwarded.iter().all(|envelope| {
            !envelope.closes_stream()
                && envelope
                    .subagent
                    .as_ref()
                    .is_some_and(|info| info.parent_tool_use_id == PARENT_ID)
        }));
        let events: Vec<AgentEvent> = forwarded
            .into_iter()
            .map(|envelope| envelope.event)
            .collect();
        assert_eq!(
            event_names(&events),
            [
                "turn_complete",
                "turn_complete",
                "error",
                "done",
                "stream_closed"
            ]
        );
    }

    /// A nested session's events come up under this session's stamp, which
    /// is still open, so its ends must not end this one, here or upstream.
    #[tokio::test]
    async fn relay_keeps_a_nested_session_ends_behind() {
        let (upstream, mut parent_rx) = parent_upstream();
        let (done_tx, done_rx) = watch::channel((0, SessionStats::default()));
        let (guard, sub_events) = event_stream();
        let nested = subagent_info().get().cloned();
        let [error, done] = run_end();
        for event in [error, done, AgentEvent::StreamClosed] {
            guard
                .sender(RUN_ID)
                .send_envelope(Envelope {
                    event,
                    subagent: nested.clone(),
                    run_id: RUN_ID,
                })
                .unwrap();
        }
        drop(guard);

        relay_session_events(
            sub_events,
            upstream,
            subagent_info(),
            done_tx,
            None,
            None,
            Arc::default(),
        )
        .await;

        assert_eq!(done_rx.borrow().0, 0);
        let forwarded = iter::from_fn(|| parent_rx.try_recv().ok())
            .map(|envelope| envelope.event)
            .collect::<Vec<_>>();
        assert_eq!(event_names(&forwarded), ["stream_closed"]);
    }

    /// The parent's stream drops any run but its own, so the transcript a
    /// close sends has to carry the parent's run like the relayed events do.
    #[test]
    fn history_sent_to_the_parent_carries_its_run() {
        let (upstream, mut parent_rx) = parent_upstream();
        upstream.send_history(PARENT_ID, Vec::new());
        let envelope = parent_rx.try_recv().unwrap();
        assert_eq!(envelope.run_id, RUN_ID);
        assert!(matches!(
            envelope.event,
            AgentEvent::SubagentHistory { tool_use_id, .. } if tool_use_id == PARENT_ID
        ));
    }

    /// What a task told the stream of its chat, each event under the run its
    /// call left and naming the session it is from.
    fn task_events(host_rx: &mut UnboundedReceiver<Envelope>) -> Vec<AgentEvent> {
        iter::from_fn(|| host_rx.try_recv().ok())
            .map(|envelope| {
                assert_eq!(envelope.run_id, RUN_ID);
                let from = match &envelope.event {
                    AgentEvent::SubagentHistory { tool_use_id, .. } => Some(tool_use_id),
                    _ => envelope
                        .subagent
                        .as_ref()
                        .map(|info| &info.parent_tool_use_id),
                };
                assert_eq!(from.map(String::as_str), Some(PARENT_ID), "{UNSTAMPED}");
                envelope.event
            })
            .collect()
    }

    fn moved_call_ended() -> AgentEvent {
        AgentEvent::MovedCallEnded {
            id: MOVED_CALL_ID.into(),
            end: TaskEnd::Lost,
            done: None,
        }
    }

    /// The stream of the chat hears all a task says, its asks included, with a
    /// UI or without one. What names no session would read as the chat's own.
    #[test_case(true ; "in_a_ui")]
    #[test_case(false ; "headless")]
    fn a_plugin_task_reports_on_the_stream_of_its_chat(watched: bool) {
        let (upstream, mut host_rx) = chat_upstream(watched);
        let info = subagent_info().get().unwrap().clone();

        upstream.open_task(info.clone());
        for event in [
            turn(SESSION_MODEL, tokens(1, 1), 0.0),
            permission_ask(),
            moved_call_ended(),
        ] {
            upstream.send(event, Some(info.clone()));
        }
        upstream.send_history(PARENT_ID, Vec::new());
        upstream.send(
            AgentEvent::TextDelta {
                text: PARTIAL_TEXT.into(),
            },
            None,
        );
        upstream.send(AgentEvent::StreamClosed, Some(info));
        upstream.send(AgentEvent::StreamClosed, None);

        assert_eq!(
            event_names(&task_events(&mut host_rx)),
            [
                "subagent_opened",
                "turn_complete",
                "permission_request",
                "moved_call_ended",
                "subagent_history",
                "stream_closed"
            ]
        );
    }

    /// Runs a nested session whose call moved inside an outer one, and returns
    /// what the host heard, by name.
    async fn moved_inside(outer_moved: bool, watched: bool) -> Vec<String> {
        let (outer, mut host_rx) = if outer_moved {
            chat_upstream(watched)
        } else {
            parent_upstream()
        };
        let (guard, outer_events) = event_stream();
        let inner = Upstream::Chat {
            host: Some(guard.sender(RUN_ID)),
            watched,
            registry: BackgroundTasks::default(),
            id: NESTED_ID.into(),
        };
        let inner_info = SubagentInfo {
            parent_tool_use_id: NESTED_ID.into(),
            ..subagent_info().get().unwrap().clone()
        };
        let [error, done] = run_end();
        for event in [
            AgentEvent::TextDelta {
                text: PARTIAL_TEXT.into(),
            },
            AgentEvent::ToolOutput {
                id: MOVED_CALL_ID.into(),
                content: TOOL_OUTPUT.into(),
            },
            turn(NESTED_MODEL, tokens(1, 1), 0.25),
            moved_call_ended(),
            error,
            done,
            AgentEvent::StreamClosed,
        ] {
            inner.send(event, Some(inner_info.clone()));
        }
        drop(guard);
        let (done_tx, done_rx) = watch::channel((0, SessionStats::default()));

        relay_session_events(
            outer_events,
            outer,
            subagent_info(),
            done_tx,
            None,
            None,
            Arc::default(),
        )
        .await;

        assert_eq!(done_rx.borrow().0, 0);
        event_names(&task_events(&mut host_rx))
    }

    /// The nested session goes up under the outer one's stamp, so its ends
    /// must not end the outer one.
    #[test_case(true, true ; "outer_in_the_background")]
    #[test_case(false, true ; "outer_in_the_foreground")]
    #[test_case(true, false ; "outer_in_the_background_headless")]
    #[test_case(false, false ; "outer_in_the_foreground_headless")]
    #[tokio::test]
    async fn the_host_hears_a_moved_nested_session(outer_moved: bool, watched: bool) {
        assert_eq!(
            moved_inside(outer_moved, watched).await,
            [
                "text_delta",
                "turn_complete",
                "moved_call_ended",
                "stream_closed"
            ]
        );
    }

    /// A chat tab hears everything a task needs to show itself: the turns,
    /// the error, the run's `Done` (its task goes idle on it) and, once the
    /// guard drops, `StreamClosed` (its task is done).
    #[tokio::test]
    async fn relay_to_chat_forwards_run_ends_and_closes_the_task() {
        let (done_tx, done_rx) = watch::channel((0, SessionStats::default()));
        let (upstream, mut host_rx) = chat_upstream(true);

        relay_session_events(
            relayed_run(),
            upstream,
            subagent_info(),
            done_tx,
            None,
            None,
            Arc::default(),
        )
        .await;

        assert_eq!(done_rx.borrow().1.turns, 2);
        assert_eq!(
            event_names(&task_events(&mut host_rx)),
            [
                "turn_complete",
                "turn_complete",
                "error",
                "done",
                "stream_closed"
            ]
        );
    }

    /// The stream of the chat hears the turn before the move and everything
    /// after it once, in order, and the run's bill so far lands on the moved
    /// call's entry, whose id a top-level `task` shares.
    #[tokio::test]
    async fn relay_follows_a_moved_call_to_its_chat_in_order() {
        let (chat, _mailbox, _seed) = live_chat();
        let (_run_trigger, run) = CancelToken::new();
        let call = Arc::new(CallScope::new(PARENT_ID.into(), &run));
        let registry = BackgroundTasks::default();
        registry.register(call_entry(chat, PARENT_ID)).unwrap();
        let (parent_tx, mut parent_rx) = unbounded_channel();
        let upstream = Upstream::Parent {
            tx: EventSender::new(parent_tx, RUN_ID),
            adoption: Some(Adoption {
                call: Arc::clone(&call),
                watched: true,
                registry: registry.clone(),
                id: PARENT_ID.into(),
            }),
        };
        let (guard, sub_events) = event_stream();
        let sub_tx = guard.sender(RUN_ID);
        let (done_tx, done_rx) = watch::channel((0, SessionStats::default()));
        let moving = async {
            sub_tx
                .send(turn(SESSION_MODEL, tokens(100, 20), 0.25))
                .unwrap();
            let before = parent_rx.recv().await.unwrap();
            let trigger = call.move_to(home(chat, PARENT_ID)).unwrap();
            let [error, done] = run_end();
            for event in [turn(SESSION_MODEL, tokens(50, 10), 0.5), error, done] {
                sub_tx.send(event).unwrap();
            }
            drop(guard);
            (before, trigger)
        };

        let ((before, _trigger), ()) = futures::future::join(
            moving,
            relay_session_events(
                sub_events,
                upstream,
                subagent_info(),
                done_tx,
                None,
                None,
                Arc::default(),
            ),
        )
        .await;

        assert!(matches!(before.event, AgentEvent::TurnComplete(_)));
        assert_eq!(before.run_id, RUN_ID);
        assert_eq!(
            event_names(&task_events(&mut parent_rx)),
            ["turn_complete", "error", "done", "stream_closed"]
        );
        assert_eq!(done_rx.borrow().1.turns, 2);
        let costs = registry
            .list(chat)
            .into_iter()
            .map(|info| info.cost)
            .collect::<Vec<_>>();
        assert_eq!(costs, [Some(0.75)]);
    }

    /// A cancel that drops a background prompt mid-run drops the run too, so
    /// no `Done` comes. The tab must still hear the run ended, or its task
    /// stays working. The error bills what the run spent before the cancel.
    #[tokio::test]
    async fn dropped_background_prompt_still_ends_the_run_in_its_tab() {
        let (guard, sub_events) = event_stream();
        let ledger = Arc::new(RunLedger::default());
        let settle = PromptSettle::new(guard.sender(RUN_ID), Arc::clone(&ledger));
        ledger.add(DONE_USAGE, None, None);
        drop(settle);
        drop(guard);
        let (done_tx, done_rx) = watch::channel((0, SessionStats::default()));
        let (upstream, mut host_rx) = chat_upstream(true);

        relay_session_events(
            sub_events,
            upstream,
            subagent_info(),
            done_tx,
            None,
            None,
            Arc::default(),
        )
        .await;

        assert_eq!(done_rx.borrow().0, RUN_ID);
        let events = task_events(&mut host_rx);
        assert!(
            matches!(
                events.as_slice(),
                [AgentEvent::Error { message, auth: false, totals }, AgentEvent::StreamClosed]
                    if message == CANCELLED_MSG && totals.usage == DONE_USAGE
            ),
            "{:?}",
            event_names(&events)
        );
    }

    /// Its tool result says the run was cut, so an error here would tell it
    /// twice. The relay still answers the prompt that waits for its last run.
    #[tokio::test]
    async fn a_cut_foreground_prompt_sends_its_parent_no_error() {
        let (guard, sub_events) = event_stream();
        drop(PromptSettle::new(guard.sender(RUN_ID), Arc::default()));
        drop(guard);
        let (done_tx, done_rx) = watch::channel((0, SessionStats::default()));
        let (upstream, mut parent_rx) = parent_upstream();

        relay_session_events(
            sub_events,
            upstream,
            subagent_info(),
            done_tx,
            None,
            None,
            Arc::default(),
        )
        .await;

        assert_eq!(done_rx.borrow().0, RUN_ID);
        assert_eq!(event_names(&task_events(&mut parent_rx)), ["stream_closed"]);
    }

    fn own(event: AgentEvent) -> Envelope {
        Envelope {
            event,
            subagent: None,
            run_id: RUN_ID,
        }
    }

    fn nested(event: AgentEvent) -> Envelope {
        Envelope {
            subagent: subagent_info().get().cloned(),
            ..own(event)
        }
    }

    /// One run with an event of every kind a card shows, and of every kind it
    /// must not: live output, the transcript and a nested run.
    fn activity_run() -> Vec<Envelope> {
        let [error, done] = run_end();
        let text = || AgentEvent::TextDelta {
            text: PARTIAL_TEXT.into(),
        };
        vec![
            own(text()),
            own(AgentEvent::ToolPending {
                id: CALL_ID.into(),
                name: ASKING_TOOL.into(),
            }),
            own(AgentEvent::ToolStart(Box::new(ToolStartEvent {
                id: CALL_ID.into(),
                tool: ASKING_TOOL.into(),
                summary: CALL_SUMMARY.into(),
                render_header: None,
                annotation: None,
                input: None,
                raw_input: None,
                compact_header: None,
            }))),
            own(AgentEvent::ToolOutput {
                id: CALL_ID.into(),
                content: TOOL_OUTPUT.into(),
            }),
            nested(text()),
            nested(turn(NESTED_MODEL, tokens(100, 20), 0.25)),
            own(AgentEvent::ToolDone(Box::new(ToolDoneEvent::new(
                CALL_ID.into(),
                ASKING_TOOL.into(),
                ToolOutput::Plain(TOOL_OUTPUT.into()),
                false,
            )))),
            own(turn(SESSION_MODEL, tokens(50, 10), 0.5)),
            own(AgentEvent::SubagentHistory {
                tool_use_id: CALL_ID.into(),
                messages: Vec::new(),
            }),
            own(error),
            own(done),
        ]
    }

    async fn relay_activity_run(watched: bool) -> (Vec<String>, Vec<SessionActivity>) {
        let (upstream, mut parent_rx) = parent_upstream();
        let (feed_tx, mut feed) = unbounded_channel();
        let (guard, sub_events) = event_stream();
        let sub_tx = guard.sender(RUN_ID);
        for envelope in activity_run() {
            sub_tx.send_envelope(envelope).unwrap();
        }
        drop(guard);

        relay_session_events(
            sub_events,
            upstream,
            subagent_info(),
            watch::channel((0, SessionStats::default())).0,
            None,
            watched.then(|| {
                watch::channel(Some(PromptFeed {
                    first_run: RUN_ID,
                    view: true,
                    observe: false,
                    tx: feed_tx,
                }))
                .1
            }),
            Arc::default(),
        )
        .await;

        let parent: Vec<_> = iter::from_fn(|| parent_rx.try_recv().ok())
            .map(|envelope| envelope.event)
            .collect();
        (
            event_names(&parent),
            iter::from_fn(|| feed.try_recv().ok()).collect(),
        )
    }

    /// A nested subagent's turn must not count as one of this session's, and
    /// the parent must hear the same run whether a card watches or not.
    #[tokio::test]
    async fn the_feed_copies_only_what_the_session_did_itself() {
        let (watched, feed) = relay_activity_run(true).await;
        let (unwatched, _) = relay_activity_run(false).await;

        assert_eq!(watched, unwatched);
        assert_eq!(
            feed,
            [
                SessionActivity::Text(PARTIAL_TEXT.into()),
                SessionActivity::ToolStart {
                    id: CALL_ID.into(),
                    tool: ASKING_TOOL.into(),
                    header: vec![SnapshotSpan {
                        text: CALL_SUMMARY.into(),
                        style: SpanStyle::Named(STYLE_TOOL.into()),
                    }],
                    pinned: false,
                },
                SessionActivity::ToolOutput {
                    id: CALL_ID.into(),
                    tail: OutputTail::of(TOOL_OUTPUT),
                },
                SessionActivity::ToolDone {
                    id: CALL_ID.into(),
                    ok: true,
                    annotation: ToolOutput::Plain(TOOL_OUTPUT.into()).annotation(),
                    tail: OutputTail::of(TOOL_OUTPUT),
                },
                SessionActivity::TurnDone,
            ]
        );
    }

    /// A host shows the transcript of every subagent from what its history
    /// reports. What a resumed one took over was told by the one that failed.
    #[tokio::test]
    async fn a_resumed_session_reports_what_follows_its_checkpoint() {
        let lua = Lua::new();
        let (parent_tx, mut parent_rx) = unbounded_channel();
        let parent = EventSender::new(parent_tx, RUN_ID);
        let mut ctx = stub_ctx_with(&AgentMode::Build, Some(&parent), Some(PARENT_ID));
        let (mut requests, replies) = scripted_provider(&mut ctx);
        for reply in [FIRST_REPLY, WOKEN_REPLY] {
            replies.send(reply).unwrap();
        }
        let failed = native_session(&lua, &ctx).await;
        prompt_text(&lua, &failed).await;
        let saved = checkpoint(&lua, &failed.borrow().unwrap()).unwrap();
        close(lua.clone(), failed.borrow().unwrap(), None)
            .await
            .unwrap();
        reported_until_closed(&mut parent_rx).await;

        let opts = lua.create_table().unwrap();
        opts.set("checkpoint", saved).unwrap();
        let resumed = session_with(&lua, &ctx, opts).await;
        prompt_text(&lua, &resumed).await;
        close(lua.clone(), resumed.borrow().unwrap(), None)
            .await
            .unwrap();

        assert_eq!(
            reported_until_closed(&mut parent_rx).await,
            [SESSION_PROMPT, WOKEN_REPLY]
        );
        requests.try_recv().unwrap();
        let asked = requests.try_recv().unwrap().messages;
        let texts: Vec<_> = asked
            .iter()
            .filter_map(Message::first_text_content)
            .collect();
        assert_eq!(texts, [SESSION_PROMPT, FIRST_REPLY, SESSION_PROMPT]);
    }

    /// The messages a subagent's history told its parent, until it closed.
    async fn reported_until_closed(parent_rx: &mut UnboundedReceiver<Envelope>) -> Vec<String> {
        let mut reported = Vec::new();
        loop {
            let envelope = parent_rx.recv().await.unwrap();
            match envelope.event {
                AgentEvent::StreamClosed => return reported,
                AgentEvent::HistoryAppended { message } => {
                    assert!(envelope.subagent.is_some(), "{UNSTAMPED}");
                    reported.extend(message.first_text_content().map(str::to_owned));
                }
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn stats_follow_the_session_and_events_follow_the_prompt() {
        let lua = Lua::new();
        let (ctx, _requests) = scripted_ctx();
        let sess = native_session(&lua, &ctx).await;
        lua.globals().set("sess", sess).unwrap();
        lua.globals()
            .set("view", BufHandle::foreign(Arc::default()))
            .unwrap();
        lua.load(
            r#"
            local events = {}
            local first, err = sess:prompt("first", {
                on_event = function(ev) table.insert(events, ev) end,
            })
            assert(not err, err)
            assert(first.stats.turns == 1 and first.stats.tool_calls == 0)
            assert(#events == 1 and events[1].kind == "turn_complete")
            assert(type(events[1].input_tokens) == "number")
            local second, next_err = sess:prompt("second", { view = view })
            assert(not next_err, next_err)
            assert(second.stats.turns == 2 and first.stats.turns == 1)
            assert(#events == 1)
            sess:close()
        "#,
        )
        .exec_async()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_failed_prompt_waits_for_its_last_tool_event() {
        let lua = Lua::new();
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        let (mut requests, replies) = scripted_provider(&mut ctx);
        let sess = native_session(&lua, &ctx).await;
        let tx = session_state(&sess, |s| {
            s.sub_event_tx.with_run_id(s.sub_event_tx.run_id() + 1)
        });
        lua.globals().set("sess", sess).unwrap();
        let run = lua
            .load(
                r#"
            local failed = false
            local _, err = sess:prompt("first", {
                on_event = function(ev) failed = ev.kind == "tool_done" and ev.is_error end,
            })
            sess:close()
            return failed, err
        "#,
            )
            .eval_async::<(bool, String)>();
        let mut run = pin!(run);
        assert!(run.as_mut().now_or_never().is_none());
        requests.try_recv().unwrap();
        tx.send(AgentEvent::ToolDone(Box::new(ToolDoneEvent::new(
            CALL_ID.into(),
            ASKING_TOOL.into(),
            ToolOutput::Plain(TOOL_OUTPUT.into()),
            true,
        ))))
        .unwrap();
        drop(replies);
        assert!(run.as_mut().now_or_never().is_none());
        let (failed, err) = run.await.unwrap();
        assert_eq!(err, IGNORED_ERROR);
        assert!(failed);
    }

    #[tokio::test]
    async fn an_observer_gets_only_this_prompts_metadata_in_order() {
        let lua = Lua::new();
        let (upstream, _parent) = parent_upstream();
        let (tx, mut feed) = unbounded_channel();
        let (_, subscription) = watch::channel(Some(PromptFeed {
            first_run: RUN_ID,
            view: false,
            observe: true,
            tx,
        }));
        let (done_tx, done) = watch::channel((0, SessionStats::default()));
        let (guard, events) = event_stream();
        let sub_tx = guard.sender(RUN_ID);
        sub_tx
            .with_run_id(RUN_ID - 1)
            .send(AgentEvent::Retry {
                attempt: 1,
                message: IGNORED_ERROR.into(),
                delay_ms: 0,
            })
            .unwrap();
        sub_tx
            .send(AgentEvent::Retry {
                attempt: 2,
                message: IGNORED_ERROR.into(),
                delay_ms: 0,
            })
            .unwrap();
        for envelope in activity_run() {
            sub_tx.send_envelope(envelope).unwrap();
        }
        drop(guard);
        relay_session_events(
            events,
            upstream,
            subagent_info(),
            done_tx,
            None,
            Some(subscription),
            Arc::default(),
        )
        .await;
        let seen = lua.create_table().unwrap();
        lua.globals().set("seen", seen.clone()).unwrap();
        let callback = lua
            .load("return function(ev) table.insert(seen, ev) end")
            .eval()
            .unwrap();
        Painter::new(&mut feed, None, Some(callback)).finish(true);
        let events: Vec<Table> = seen.sequence_values().collect::<LuaResult<_>>().unwrap();
        let kinds: Vec<String> = events.iter().map(|ev| ev.get("kind").unwrap()).collect();
        assert_eq!(kinds, ["retry", "tool_start", "tool_done", "turn_complete"]);
        assert_eq!(events[0].get::<u32>("attempt").unwrap(), 2);
        assert!(!events[0].contains_key("message").unwrap());
        for event in &events[1..3] {
            assert_eq!(event.get::<String>("tool_id").unwrap(), CALL_ID);
            assert_eq!(event.get::<String>("tool").unwrap(), ASKING_TOOL);
            assert!(!event.contains_key("input").unwrap());
            assert!(!event.contains_key("output").unwrap());
        }
        assert_eq!(events[3].get::<u64>("input_tokens").unwrap(), 50);
        assert!(!events[3].contains_key("context_size").unwrap());
        let stats = &done.borrow().1;
        assert_eq!(
            (stats.turns, stats.tool_calls, stats.failed_tool_calls),
            (1, 1, 0)
        );
    }

    #[test_case("error('bad handler')" ; "errors")]
    #[test_case("coroutine.yield()" ; "yields")]
    #[tokio::test]
    async fn a_bad_observer_is_disabled_for_the_prompt(failure: &str) {
        let lua = Lua::new();
        let callback = lua
            .load(format!(
                "calls = 0; return function() calls += 1; {failure} end"
            ))
            .eval()
            .unwrap();
        let (tx, mut feed) = unbounded_channel();
        for attempt in 1..=2 {
            tx.send(SessionActivity::Progress(Progress::Retry { attempt }))
                .unwrap();
        }
        Painter::new(&mut feed, None, Some(callback)).finish(true);
        assert_eq!(lua.globals().get::<usize>("calls").unwrap(), 1);
    }

    fn shown(buf: &SharedBuf) -> Vec<String> {
        buf.read()
            .iter()
            .map(|line| line.spans.iter().map(|span| span.text.as_str()).collect())
            .collect()
    }

    /// The prompt paints on this thread, so the buffer's change hook is how a
    /// test hears a new frame without polling.
    async fn shown_until(buf: &SharedBuf, wanted: impl Fn(&[String]) -> bool) {
        let (changed_tx, mut changed) = unbounded_channel();
        buf.set_on_change(move || {
            let _ = changed_tx.send(());
        });
        timeout(SESSION_TIMEOUT, async {
            while !wanted(&shown(buf)) {
                changed.recv().await;
            }
        })
        .await
        .expect("the card never showed what the run reported");
        buf.clear_on_change();
    }

    async fn prompt_card(
        lua: &Lua,
        sess: &AnyUserData,
        buf: &Arc<SharedBuf>,
    ) -> (Option<Table>, Option<String>) {
        let opts = lua.create_table().unwrap();
        opts.set("view", BufHandle::foreign(Arc::clone(buf)))
            .unwrap();
        prompt(
            lua.clone(),
            sess.borrow().unwrap(),
            SESSION_PROMPT.into(),
            Some(opts),
        )
        .await
        .unwrap()
    }

    /// Streams one line per turn, then waits for the reply the test sends, so a
    /// test can look at the card while the run is still going.
    struct HangingProvider {
        streamed: UnboundedSender<usize>,
        turn: AtomicUsize,
        replies: AsyncMutex<UnboundedReceiver<&'static str>>,
    }

    impl Provider for HangingProvider {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            _: &'a [Message],
            _: &'a str,
            _: &'a JsonValue,
            events: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                let turn = self.turn.fetch_add(1, Ordering::SeqCst) + 1;
                events
                    .send(ProviderEvent::TextDelta {
                        text: streamed_line(turn),
                    })
                    .unwrap();
                self.streamed.send(turn).unwrap();
                let text = self.replies.lock().await.recv().await.unwrap();
                Ok(StreamResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::Text { text: text.into() }],
                        ..Default::default()
                    },
                    stop_reason: Some(StopReason::EndTurn),
                    ..Default::default()
                })
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn streamed_line(turn: usize) -> String {
        format!("{PARTIAL_TEXT} {turn}\n")
    }

    fn card_text(turn: usize) -> String {
        format!("{TEXT_MARK}{}", streamed_line(turn).trim_end())
    }

    fn detail_text(turn: usize) -> String {
        format!("{DETAIL_GUTTER}{}", streamed_line(turn).trim_end())
    }

    fn hanging_provider(
        ctx: &mut ToolContext,
    ) -> (UnboundedReceiver<usize>, UnboundedSender<&'static str>) {
        let (streamed, seen) = unbounded_channel();
        let (replies_tx, replies) = unbounded_channel();
        ctx.provider = Arc::new(HangingProvider {
            streamed,
            turn: AtomicUsize::new(0),
            replies: AsyncMutex::new(replies),
        });
        (seen, replies_tx)
    }

    #[tokio::test]
    async fn a_prompt_paints_its_card_and_leaves_it_for_the_reply() {
        let lua = Lua::new();
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        let (mut streamed, replies) = hanging_provider(&mut ctx);
        let sess = native_session(&lua, &ctx).await;
        let buf = Arc::new(SharedBuf::new());

        let ((tbl, error), ()) = futures::future::join(prompt_card(&lua, &sess, &buf), async {
            assert_eq!(streamed.recv().await, Some(1));
            shown_until(&buf, |lines| lines == [card_text(1)]).await;
            lua.globals()
                .set("view", BufHandle::foreign(Arc::clone(&buf)))
                .unwrap();
            lua.load("view:click({ row = 1 })")
                .exec_async()
                .await
                .unwrap();
            shown_until(&buf, |lines| lines == [card_text(1), detail_text(1)]).await;
            replies.send(FIRST_REPLY).unwrap();
        })
        .await;

        assert_eq!(error, None);
        let tbl = tbl.unwrap();
        assert_eq!(tbl.get::<String>("text").unwrap(), FIRST_REPLY);
        let counted: Table = tbl.get("stats").unwrap();
        let counts = ["turns", "tool_calls", "failed_tool_calls"]
            .map(|key| counted.get::<usize>(key).unwrap());
        assert_eq!(counts, [1, 0, 0]);
        assert!(click_fn(&buf).is_none());
        assert_eq!(
            shown(&buf),
            [card_text(1)],
            "the card stays, closed up, until the reply's body takes the row"
        );
        assert_eq!(buf.take().head, 0, "a finished card holds no head");
    }

    /// Dropping a prompt mid-run is how a cancelled task ends, and the drop may
    /// come from the GC, so the cancelled frame waits for the Lua thread. The
    /// session must keep its feed for the next prompt.
    #[tokio::test]
    async fn a_dropped_prompt_leaves_its_frame_for_later_and_the_next_one_paints() {
        let lua = Lua::new();
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        let (mut streamed, _replies) = hanging_provider(&mut ctx);
        let sess = native_session(&lua, &ctx).await;
        let buf = Arc::new(SharedBuf::new());

        let mut written = Vec::new();
        for turn in 1..=2 {
            let painted = async {
                assert_eq!(streamed.recv().await, Some(turn));
                shown_until(&buf, |lines| lines.last() == Some(&card_text(turn))).await;
            };
            let _ = select(
                prompt_card(&lua, &sess, &buf).boxed_local(),
                painted.boxed_local(),
            )
            .await;

            written.push(card_text(turn));
            assert_eq!(shown(&buf), written, "a drop paints nothing itself");
            owed_paints(&lua).paint();
            let left = shown(&buf);
            assert!(
                left[0].starts_with(STATS_MARK),
                "a cut run counts how far it got: {left:?}"
            );
            assert_eq!(left[1..], written);
        }
    }

    #[test_case(None ; "unassigned_default_has_no_provenance")]
    #[test_case(Some(ASSIGNED_SPEC) ; "assignment_beats_the_session_provider")]
    #[test_case(Some(STALE_SPEC) ; "stale_assignment_fails_instead_of_falling_back")]
    #[tokio::test]
    async fn task_model_selection_follows_the_tier_assignment(assigned: Option<&str>) {
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        ctx.model = Arc::new(Model::from_spec(SESSION_SPEC).unwrap());
        let ctx = AgentContext::from(&ctx);
        if let Some(spec) = assigned {
            model_registry::set(spec.into(), ModelTier::Weak);
        }

        let resolved = resolve_model_from_ctx(&ctx, Some(ModelTier::Weak.to_string().as_str()))
            .await
            .map(|(model, tier)| (model.spec(), tier));
        match assigned.map(|spec| (spec, Model::from_spec(spec))) {
            None => {
                let (spec, tier) = resolved.unwrap();
                assert_eq!(spec.split_once('/').unwrap().0, &*ctx.model.provider);
                assert_eq!(tier, None);
            }
            Some((spec, Ok(_))) => {
                assert_eq!(resolved, Ok((spec.to_owned(), Some(ModelTier::Weak))));
            }
            Some((spec, Err(cause))) => {
                assert_eq!(resolved, Err(stale_tier_err(ModelTier::Weak, spec, cause)));
            }
        }
    }

    enum OpenedBy {
        ACall,
        APlugin,
    }

    /// The provider brings an id the session already used, and all outputs of
    /// a session are stored in one map.
    #[test_case(OpenedBy::ACall ; "opened_by_a_call")]
    #[test_case(OpenedBy::APlugin ; "opened_by_a_plugin_on_the_chat")]
    #[tokio::test]
    async fn a_subagent_never_takes_a_call_id_of_its_session(opened_by: OpenedBy) {
        let lua = Lua::new();
        let (_, _mailbox, seed) = live_chat();
        let mut ctx = match opened_by {
            OpenedBy::ACall => stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID)),
            OpenedBy::APlugin => seed.tool_context(CancelToken::none()),
        };
        let used = match opened_by {
            OpenedBy::ACall => ctx.call_ids.clone(),
            OpenedBy::APlugin => seed.call_ids.clone(),
        };
        let _root = History::new(vec![Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(HANG_CALL_ID, HANG_TOOL, json!({}))],
            ..Default::default()
        }])
        .with_call_ids(used);
        let (requests_tx, requests) = channel();
        ctx.provider = Arc::new(HangingToolProvider {
            requests: requests_tx,
        });
        let sess = native_session(&lua, &ctx).await;
        let answering = maki_agent::tools::local_tool(ToolAudience::all(), |_, _| {
            Box::pin(async { Ok(TOOL_OUTPUT.into()) })
        });
        sess.borrow::<LuaSession>()
            .unwrap()
            .inner
            .lock()
            .await
            .run
            .local_tools = Arc::new(HashMap::from([(HANG_TOOL.to_owned(), answering)]));

        let result = prompt_text(&lua, &sess).await;
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();

        assert_eq!(result, (Some(CHILD_RESPONSE.to_owned()), None));
        let last = requests.try_iter().last().unwrap();
        let called: Vec<&str> = last
            .iter()
            .flat_map(Message::tool_uses)
            .map(|(id, ..)| id)
            .collect();
        assert_eq!(called.len(), 1);
        assert_ne!(called[0], HANG_CALL_ID, "{ONE_CALL_PER_ID}");
    }

    fn live_chat() -> (MakiId, SessionMailbox, Arc<AgentSeed>) {
        let chat = MakiId::generate();
        let mailbox = SessionMailbox::register(chat);
        let seed = mailbox.publish_seed(stub_seed(chat));
        (chat, mailbox, seed)
    }

    /// The call's plugin differs from the sessions' own, which name their
    /// entries and tabs.
    fn home(chat: MakiId, call_id: &str) -> TaskHome {
        TaskHome {
            chat,
            id: call_id.into(),
            plugin: Arc::from(CALL_PLUGIN),
        }
    }

    fn call_entry(chat: MakiId, call_id: &str) -> BackgroundTask {
        BackgroundTask {
            info: BackgroundInfo {
                id: call_id.into(),
                plugin: Arc::from(PLUGIN),
                name: String::new(),
                kind: Kind::Call {
                    tool: Arc::from(CALL_TOOL),
                },
                started_at: 0,
                cost: None,
            },
            session: chat,
            task: None,
            stopped: None,
            control: None,
            replied: false,
            cancel: Fire::Owned(CancelToken::new().0),
            mailbox: None,
            events: None,
        }
    }

    /// A model call's ctx as dispatch builds it: one scope under the run.
    fn call_ctx(run: &CancelToken, tool_use_id: Option<&str>) -> (ToolContext, Arc<CallScope>) {
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, tool_use_id);
        let call = Arc::new(CallScope::new(CALL_ID.into(), run));
        ctx.cancel = call.cancel().clone();
        ctx.call = Some(Arc::clone(&call));
        (ctx, call)
    }

    /// The runtime's move commit, minus the call's own entry.
    fn move_call(lua: &Lua, call: &CallScope, chat: MakiId) -> MovedTrigger {
        let home = home(chat, CALL_ID);
        let (claim, trigger) = call.claim_move().unwrap();
        let registry = BackgroundTasks::of(lua);
        for stub in claim.land(home.clone()) {
            adopt_session(&registry, &home, stub);
        }
        trigger
    }

    fn session_state<T>(sess: &AnyUserData, read: impl FnOnce(&RunState) -> T) -> T {
        let session = sess.borrow::<LuaSession>().unwrap();
        let state = session.inner.try_lock().unwrap();
        read(&state.run)
    }

    fn session_cancelled(sess: &AnyUserData) -> bool {
        let sess = sess.borrow::<LuaSession>().unwrap();
        sess.cancellation.control.token().is_cancelled()
    }

    fn session_ui_id(sess: &AnyUserData) -> String {
        sess.borrow::<LuaSession>()
            .unwrap()
            .cancellation
            .ui_id
            .clone()
    }

    enum Opened {
        BeforeTheMove,
        AfterTheMove,
    }

    /// Hands back the moved call's trigger too: dropping it ends the call.
    async fn open_under_moved_call(
        lua: &Lua,
        ctx: &ToolContext,
        call: &CallScope,
        chat: MakiId,
        opened: Opened,
    ) -> (AnyUserData, MovedTrigger) {
        match opened {
            Opened::BeforeTheMove => {
                let sess = native_session(lua, ctx).await;
                (sess, move_call(lua, call, chat))
            }
            Opened::AfterTheMove => {
                let trigger = move_call(lua, call, chat);
                (native_session(lua, ctx).await, trigger)
            }
        }
    }

    /// Run end drains `subagent_cancels` and fires the run token. Both must
    /// leave a session alone once its call moved.
    #[test_case(false ; "an_unmoved_session_ends_with_the_run")]
    #[test_case(true ; "a_moved_session_outlives_the_run")]
    #[tokio::test]
    async fn run_end_reaches_a_session_only_until_its_call_moves(moved: bool) {
        let lua = Lua::new();
        let (run_trigger, run) = CancelToken::new();
        let (ctx, call) = call_ctx(&run, Some(CALL_ID));
        let sess = native_session(&lua, &ctx).await;
        let _call_trigger = moved.then(|| call.move_to(home(MakiId::generate(), CALL_ID)).unwrap());

        ctx.subagent_cancels.cancel_all();
        assert!(!session_cancelled(&sess));
        run_trigger.cancel();
        assert_eq!(session_cancelled(&sess), !moved);
    }

    /// Esc on a subagent's row cancels its id, before or after it opened.
    #[test_case(true ; "cancelled_before_it_opens")]
    #[test_case(false ; "cancelled_while_open")]
    #[tokio::test]
    async fn cancelling_its_id_stops_a_session(before_open: bool) {
        let lua = Lua::new();
        let ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        if before_open {
            ctx.subagent_cancels.cancel(PARENT_ID.to_owned());
        }
        let sess = native_session(&lua, &ctx).await;
        if !before_open {
            ctx.subagent_cancels.cancel(PARENT_ID.to_owned());
        }
        assert!(session_cancelled(&sess));
    }

    #[test_case(false ; "a_watched_call")]
    #[test_case(true ; "work_already_in_the_background")]
    #[tokio::test]
    async fn a_session_honours_plan_mode_once_its_call_moves(inherited: bool) {
        let lua = Lua::new();
        let (_run_trigger, run) = CancelToken::new();
        let (mut ctx, call) = call_ctx(&run, Some(CALL_ID));
        let owner = MakiId::generate();
        if inherited {
            ctx.background_for = BackgroundFor::Chat(owner);
        }
        let sess = native_session(&lua, &ctx).await;
        let blocked_by = || session_state(&sess, |state| state.params.background_for.chat());
        assert_eq!(blocked_by(), inherited.then_some(owner));

        let chat = MakiId::generate();
        let _call_trigger = call.move_to(home(chat, CALL_ID)).unwrap();
        assert_eq!(blocked_by(), Some(if inherited { owner } else { chat }));
    }

    /// Esc in the adopted tab of a subagent a moved `batch` runs. Its prompt
    /// and every send after it learn the user stopped it.
    #[test_case(Opened::BeforeTheMove ; "opened_before_the_move")]
    #[test_case(Opened::AfterTheMove ; "opened_after_the_move")]
    #[tokio::test]
    async fn a_nested_session_under_a_moved_call_stops_by_its_own_id(opened: Opened) {
        let lua = Lua::new();
        let (chat, _mailbox, _seed) = live_chat();
        let (_run_trigger, run) = CancelToken::new();
        let (ctx, call) = call_ctx(&run, None);
        let registry = BackgroundTasks::of(&lua);
        let (sess, _call_trigger) = open_under_moved_call(&lua, &ctx, &call, chat, opened).await;
        let id = session_ui_id(&sess);
        let kinds = registry
            .list(chat)
            .into_iter()
            .map(|info| (info.id, info.kind))
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [(
                id.clone(),
                Kind::Nested {
                    parent: CALL_ID.into()
                }
            )]
        );

        registry.stop(&id, Cutter::User);
        assert!(session_cancelled(&sess));
        assert!(!call.cancel().is_cancelled());
        assert!(registry.list(chat).is_empty());
        let (_, error) = send(&lua, &sess.borrow().unwrap(), NUDGE.into(), None).unwrap();
        assert_eq!(error, Some(EndReason::Stopped(Cutter::User).to_string()));
    }

    /// A host stops the call by its id alone, and each session under it has to
    /// hear who it was, whenever it opened.
    #[test_case(None ; "of_a_call_that_never_moved")]
    #[test_case(Some(Opened::BeforeTheMove) ; "opened_before_the_move")]
    #[test_case(Some(Opened::AfterTheMove) ; "opened_after_the_move")]
    #[tokio::test]
    async fn a_stop_of_the_call_reaches_the_sessions_under_it(opened: Option<Opened>) {
        let lua = Lua::new();
        let (chat, mailbox, _seed) = live_chat();
        let (_run_trigger, run) = CancelToken::new();
        let (ctx, call) = call_ctx(&run, None);
        let _hold = mailbox.hold_call(&call);
        let (sess, _call_trigger) = match opened {
            None => (native_session(&lua, &ctx).await, None),
            Some(opened) => {
                let (sess, trigger) = open_under_moved_call(&lua, &ctx, &call, chat, opened).await;
                (sess, Some(trigger))
            }
        };

        assert!(mailbox.cancel_call(CALL_ID));

        let ended = sess.borrow::<LuaSession>().unwrap();
        let ended = ended.cancellation.control.ended();
        assert_eq!(ended, Some(EndReason::Stopped(Cutter::User)));
        assert!(call.cancel().is_cancelled());
        assert!(!mailbox.cancel_call(CALL_ID));
    }

    /// A top-level `task` shares its id with the call, so the call's entry
    /// is its only one, and its close must not retire that entry.
    #[test_case(Some(CALL_ID), Opened::BeforeTheMove, 1 ; "top_level_opened_before_the_move")]
    #[test_case(Some(CALL_ID), Opened::AfterTheMove, 1 ; "top_level_opened_after_the_move")]
    #[test_case(None, Opened::BeforeTheMove, 2 ; "nested_opened_before_the_move")]
    #[test_case(None, Opened::AfterTheMove, 2 ; "nested_opened_after_the_move")]
    #[tokio::test]
    async fn closing_an_adopted_session_leaves_the_call_entry(
        tool_use_id: Option<&str>,
        opened: Opened,
        while_open: usize,
    ) {
        let lua = Lua::new();
        let (chat, _mailbox, _seed) = live_chat();
        let (_run_trigger, run) = CancelToken::new();
        let (ctx, call) = call_ctx(&run, tool_use_id);
        let registry = BackgroundTasks::of(&lua);
        registry.register(call_entry(chat, CALL_ID)).unwrap();
        let (sess, _call_trigger) = open_under_moved_call(&lua, &ctx, &call, chat, opened).await;
        assert_eq!(registry.list(chat).len(), while_open);
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();
        let kinds = registry
            .list(chat)
            .into_iter()
            .map(|info| info.kind)
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [Kind::Call {
                tool: Arc::from(CALL_TOOL)
            }]
        );
    }

    /// What a request carried, down to the parts the prompt cache keys on.
    struct ScriptedRequest {
        system: String,
        tools: JsonValue,
        messages: Vec<Message>,
    }

    /// Answers each request with the next reply and hands over what it carried.
    /// A request waits for its reply while the sender lives, and fails once
    /// it is gone.
    struct ScriptedProvider {
        requests: UnboundedSender<ScriptedRequest>,
        replies: AsyncMutex<UnboundedReceiver<&'static str>>,
    }

    impl Provider for ScriptedProvider {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            messages: &'a [Message],
            system: &'a str,
            tools: &'a JsonValue,
            _: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                self.requests
                    .send(ScriptedRequest {
                        system: system.to_owned(),
                        tools: tools.clone(),
                        messages: messages.to_vec(),
                    })
                    .unwrap();
                Ok(StreamResponse {
                    message: Message {
                        role: Role::Assistant,
                        content: vec![ContentBlock::Text {
                            text: self
                                .replies
                                .lock()
                                .await
                                .recv()
                                .await
                                .ok_or_else(|| AgentError::Config {
                                    message: IGNORED_ERROR.into(),
                                })?
                                .into(),
                        }],
                        ..Default::default()
                    },
                    stop_reason: Some(StopReason::EndTurn),
                    ..Default::default()
                })
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn scripted_provider(
        ctx: &mut ToolContext,
    ) -> (
        UnboundedReceiver<ScriptedRequest>,
        UnboundedSender<&'static str>,
    ) {
        let (requests_tx, requests) = unbounded_channel();
        let (replies_tx, replies) = unbounded_channel();
        ctx.provider = Arc::new(ScriptedProvider {
            requests: requests_tx,
            replies: AsyncMutex::new(replies),
        });
        (requests, replies_tx)
    }

    fn scripted_ctx() -> (ToolContext, UnboundedReceiver<ScriptedRequest>) {
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        let (requests, replies) = scripted_provider(&mut ctx);
        for reply in [FIRST_REPLY, WOKEN_REPLY] {
            replies.send(reply).unwrap();
        }
        (ctx, requests)
    }

    fn session_mailbox(sess: &AnyUserData) -> SessionMailbox {
        sess.borrow::<LuaSession>()
            .unwrap()
            .cancellation
            .mailbox
            .clone()
    }

    async fn prompt_text(lua: &Lua, sess: &AnyUserData) -> (Option<String>, Option<String>) {
        let (tbl, error) = prompt(
            lua.clone(),
            sess.borrow().unwrap(),
            SESSION_PROMPT.into(),
            None,
        )
        .await
        .unwrap();
        (tbl.map(|tbl| tbl.get("text").unwrap()), error)
    }

    fn moved_call_notice(wake: bool) -> BackgroundNotice<'static> {
        BackgroundNotice {
            markdown: false,
            text: NOTICE_TEXT.into(),
            display: None,
            wake,
            end: TaskEnd::Finished,
        }
    }

    /// Answers each request with the next whole response, stop reason included.
    struct ResponseProvider(AsyncMutex<VecDeque<StreamResponse>>);

    impl Provider for ResponseProvider {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            _: &'a [Message],
            _: &'a str,
            _: &'a JsonValue,
            _: &'a UnboundedSender<ProviderEvent>,
            _: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move { Ok(self.0.lock().await.pop_front().unwrap()) })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn response(text: &str, stop_reason: StopReason) -> StreamResponse {
        StreamResponse {
            message: Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text { text: text.into() }],
                ..Default::default()
            },
            stop_reason: Some(stop_reason),
            ..Default::default()
        }
    }

    fn tool_response(text: &str) -> StreamResponse {
        let mut response = response(text, StopReason::ToolUse);
        response
            .message
            .content
            .push(ContentBlock::tool_use(CALL_ID, OTHER_TOOL, json!({})));
        response
    }

    /// The parent only sees this text, so a report cut at the output limit
    /// has to come back whole, without the text of the turns before it.
    #[test_case(vec![
        tool_response(FIRST_REPLY),
        response("The bug is in au", StopReason::MaxTokens),
        response("th.rs, ", StopReason::MaxTokens),
        response("line 7.", StopReason::EndTurn),
    ] ; "after_a_tool_call")]
    #[test_case(vec![
        response("The bug is in ", StopReason::MaxTokens),
        response("", StopReason::MaxTokens),
        response("auth.rs, line 7.", StopReason::EndTurn),
    ] ; "with_an_empty_part")]
    #[test_case(vec![
        tool_response(FIRST_REPLY),
        response("The bug is in ", StopReason::MaxTokens),
        response("", StopReason::EndTurn),
        response("auth.rs, line 7.", StopReason::EndTurn),
    ] ; "nudged_after_an_empty_part")]
    #[test_case(vec![
        response("The bug ", StopReason::MaxTokens),
        response("is in ", StopReason::MaxTokens),
        response("auth.rs, ", StopReason::MaxTokens),
        response("line 7.", StopReason::MaxTokens),
    ] ; "out_of_continuations")]
    #[tokio::test]
    async fn a_cut_answer_comes_back_whole(mut responses: Vec<StreamResponse>) {
        let lua = Lua::new();
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        responses.push(response(CHILD_RESPONSE, StopReason::EndTurn));
        ctx.provider = Arc::new(ResponseProvider(AsyncMutex::new(responses.into())));
        let sess = native_session(&lua, &ctx).await;

        for answer in [WHOLE_ANSWER, CHILD_RESPONSE] {
            assert_eq!(
                prompt_text(&lua, &sess).await,
                (Some(answer.to_owned()), None)
            );
        }
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();
    }

    /// The earlier prompts make the old transcript at least as long as the
    /// compacted one, so an index taken before the prompt misses the answer.
    #[tokio::test]
    async fn a_prompt_that_compacts_mid_run_returns_its_whole_answer() {
        let lua = Lua::new();
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        let mut filling = response("The bug is in ", StopReason::MaxTokens);
        filling.usage.input = u64::from(ctx.model.context_window);
        let replies = [
            response(FIRST_REPLY, StopReason::EndTurn),
            response(FIRST_REPLY, StopReason::EndTurn),
            response(FIRST_REPLY, StopReason::EndTurn),
            filling,
            response(SUMMARY, StopReason::EndTurn),
            response("auth.rs, line 7.", StopReason::EndTurn),
        ];
        ctx.provider = Arc::new(ResponseProvider(AsyncMutex::new(replies.into())));
        let sess = native_session(&lua, &ctx).await;
        for _ in 0..3 {
            prompt_text(&lua, &sess).await;
        }

        assert_eq!(
            prompt_text(&lua, &sess).await,
            (Some(WHOLE_ANSWER.to_owned()), None)
        );
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();
    }

    /// The agent loop's own append-only contract: `system` and `tools` stay
    /// put and earlier messages are never edited.
    #[track_caller]
    fn assert_append_only(prev: &ScriptedRequest, next: &ScriptedRequest) {
        assert_eq!(prev.system, next.system, "system changed");
        assert_eq!(prev.tools, next.tools, "tools changed");
        assert!(
            next.messages.starts_with(&prev.messages),
            "earlier messages were edited"
        );
    }

    fn texts(messages: &[Message]) -> Vec<&str> {
        messages
            .iter()
            .filter_map(Message::first_text_content)
            .collect()
    }

    /// The call is settled only once the first request went out, so the run
    /// that made it can't have drained the result: only the wait reads it.
    /// A user stop reports quietly, but the caller still waits on an answer
    /// that knows the call ended.
    #[test_case(false, true ; "without_moved_calls_returns_after_its_run")]
    #[test_case(true, true ; "with_a_moved_call_returns_the_woken_turn")]
    #[test_case(true, false ; "with_a_stopped_call_returns_the_woken_turn")]
    #[tokio::test]
    async fn a_prompt_waits_for_the_calls_its_session_moved(moved: bool, wake: bool) {
        let lua = Lua::new();
        let (ctx, mut requests) = scripted_ctx();
        let sess = native_session(&lua, &ctx).await;
        let mailbox = session_mailbox(&sess);
        if moved {
            mailbox.track(MOVED_CALL_ID);
        }
        let ((text, error), first) = futures::future::join(prompt_text(&lua, &sess), async {
            let first = requests.recv().await.unwrap();
            if moved {
                mailbox.settle(MOVED_CALL_ID, Some(moved_call_notice(wake)));
            }
            first
        })
        .await;
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();

        assert!(error.is_none(), "{error:?}");
        let later = iter::from_fn(|| requests.try_recv().ok()).collect::<Vec<_>>();
        if !moved {
            assert_eq!(text.as_deref(), Some(FIRST_REPLY));
            assert!(later.is_empty());
            return;
        }
        assert_eq!(text.as_deref(), Some(WOKEN_REPLY));
        let [woken] = later.as_slice() else {
            panic!("expected one woken request, got {}", later.len());
        };
        assert_append_only(&first, woken);
        let appended = texts(&woken.messages[first.messages.len()..]);
        assert_eq!(appended.first(), Some(&FIRST_REPLY));
        assert!(
            appended
                .last()
                .is_some_and(|text| text.contains(NOTICE_TEXT))
        );
        assert!(mailbox.unsettled().is_empty());
    }

    /// A call moved to the background may never end, so a message sent while
    /// the prompt waits on it has to wake the prompt by itself.
    #[tokio::test]
    async fn a_message_sent_while_waiting_for_moved_calls_wakes_the_prompt() {
        let lua = Lua::new();
        let (ctx, mut requests) = scripted_ctx();
        let sess = native_session(&lua, &ctx).await;
        let mailbox = session_mailbox(&sess);
        mailbox.track(MOVED_CALL_ID);
        let ((text, error), woken) = futures::future::join(prompt_text(&lua, &sess), async {
            requests.recv().await.unwrap();
            let session = sess.borrow::<LuaSession>().unwrap();
            let (sent, _) = send(&lua, &session, SENT_MESSAGE.into(), None).unwrap();
            assert_eq!(sent, Some(true));
            let woken = requests.recv().await.unwrap();
            mailbox.settle(MOVED_CALL_ID, None);
            woken
        })
        .await;
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();

        assert!(error.is_none(), "{error:?}");
        assert_eq!(text.as_deref(), Some(WOKEN_REPLY));
        assert!(
            texts(&woken.messages)
                .iter()
                .any(|text| text.contains(SENT_MESSAGE))
        );
    }

    /// Its token fired with no prompt left to notice, so nothing would ever
    /// read what the call it moved reports.
    #[test_case(false ; "between_prompts")]
    #[test_case(true ; "after_its_prompt_was_dropped")]
    #[tokio::test]
    async fn a_fired_session_token_stops_its_moved_calls(prompted: bool) {
        let lua = Lua::new();
        let (ctx, mut requests) = scripted_ctx();
        let (chat, _chat_mailbox, _seed) = live_chat();
        let sess = native_session(&lua, &ctx).await;
        let (work_trigger, work) = CancelToken::new();
        BackgroundTasks::of(&lua)
            .register(BackgroundTask {
                cancel: Fire::Owned(work_trigger),
                mailbox: Some(session_mailbox(&sess)),
                ..call_entry(chat, MOVED_CALL_ID)
            })
            .unwrap();
        if prompted {
            let prompt = pin!(prompt_text(&lua, &sess));
            let first_request = pin!(requests.recv());
            let _ = select(prompt, first_request).await;
        }

        ctx.subagent_cancels.cancel(PARENT_ID.to_owned());
        work.cancelled().await;
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn cancelling_a_session_ends_its_prompt_waiting_for_moved_calls() {
        let lua = Lua::new();
        let (ctx, mut requests) = scripted_ctx();
        let sess = native_session(&lua, &ctx).await;
        session_mailbox(&sess).track(MOVED_CALL_ID);
        let ((_, error), ()) = futures::future::join(prompt_text(&lua, &sess), async {
            requests.recv().await.unwrap();
            ctx.subagent_cancels.cancel(PARENT_ID.to_owned());
        })
        .await;
        assert_eq!(error.as_deref(), Some(CANCELLED_MSG));
        assert!(requests.is_empty());
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();
    }

    /// A coordinator reads a moved subagent while its run holds the session
    /// lock. A top-level `task` shares the call's entry and a nested one gets
    /// its own, so both must report where the call does.
    #[test_case(Some(CALL_ID) ; "top_level")]
    #[test_case(None ; "nested")]
    #[tokio::test]
    async fn task_messages_reads_a_moved_session_mid_run(tool_use_id: Option<&str>) {
        let lua = Lua::new();
        let (chat, chat_mailbox, _seed) = live_chat();
        install_task_table(&lua, &chat_mailbox);
        let (_run_trigger, run) = CancelToken::new();
        let (mut ctx, call) = call_ctx(&run, tool_use_id);
        let (mut requests, replies) = scripted_provider(&mut ctx);
        BackgroundTasks::of(&lua)
            .register(BackgroundTask {
                mailbox: Some(chat_mailbox.clone()),
                ..call_entry(chat, CALL_ID)
            })
            .unwrap();
        let (sess, _call_trigger) =
            open_under_moved_call(&lua, &ctx, &call, chat, Opened::BeforeTheMove).await;
        let id = session_ui_id(&sess);
        replies.send(FIRST_REPLY).unwrap();
        prompt_text(&lua, &sess).await;
        while requests.try_recv().is_ok() {}
        let (_, peeked) = futures::future::join(prompt_text(&lua, &sess), async {
            requests.recv().await.unwrap();
            let peeked = [peek(&lua, &id, None).await, peek(&lua, &id, Some(2)).await];
            replies.send(WOKEN_REPLY).unwrap();
            peeked
        })
        .await;
        let all = [SESSION_PROMPT, FIRST_REPLY, SESSION_PROMPT].map(String::from);
        assert_eq!(
            peeked.map(Result::unwrap),
            [(Some(all.to_vec()), None), (Some(all[1..].to_vec()), None)]
        );

        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();
        for gone in [id.as_str(), UNKNOWN_TASK_ID] {
            let (_, error) = peek(&lua, gone, None).await.unwrap();
            assert_eq!(
                error,
                Some(format!("{NO_RUNNING_SUBAGENT} {gone}; {NONE_RUNNING}"))
            );
        }
    }

    struct Origin {
        id: MakiId,
        mirror: SharedMessages,
        snapshot: Arc<HistorySnapshot>,
    }

    impl Origin {
        fn publish(snapshot: HistorySnapshot) -> Self {
            let id = MakiId::generate();
            let mirror: SharedMessages = Arc::new(ArcSwap::from_pointee(snapshot));
            publish_live_history(id, &mirror);
            Self {
                id,
                snapshot: mirror.load_full(),
                mirror,
            }
        }
    }

    /// A live chat in the middle of a tool call, and `ctx` set up as one of its
    /// calls. One MCP server connected after its first request, and its prompt
    /// states another cwd. `sent` is false for a chat that was only resumed.
    fn origin_chat(ctx: &mut ToolContext, sent: bool) -> Origin {
        for (name, audience) in [
            (MAIN_ONLY_TOOL, ToolAudience::MAIN),
            (SHARED_TOOL, ToolAudience::all()),
        ] {
            let source = ToolSource {
                plugin: PLUGIN.into(),
            };
            let _ = ToolRegistry::global().register(mock_tool(name, audience), source);
        }
        ctx.model = Arc::new(Model::from_spec(FORK_SPEC).unwrap());
        ctx.mcp = Some(stub_session(&[EARLY_MCP, LATE_MCP]));

        let deferral = ToolDeferral::for_model(&ctx.model);
        let mut wire = json!([{ "name": MAIN_ONLY_TOOL }, { "name": SHARED_TOOL }]);
        let base = wire.as_array().unwrap().len();
        stub_session(&[EARLY_MCP]).extend_tools(&mut wire, deferral);
        stub_session(&[EARLY_MCP, LATE_MCP]).append_late_tools(&mut wire, deferral);
        let mcp_tools = wire.as_array().unwrap()[base..].to_vec();
        let facts = PromptFacts {
            date: maki_agent::template::env_vars()
                .apply("{date}")
                .into_owned(),
            cwd: FORK_CWD.into(),
            model: FORK_SPEC.into(),
            ..Default::default()
        };

        let mut snapshot = HistorySnapshot::new(vec![
            Message::user(FORK_QUESTION.into()),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: FIRST_REPLY.into(),
                        signature: Some(FORK_SIGNATURE.into()),
                        reasoning_id: None,
                        progress_update: false,
                    },
                    ContentBlock::tool_use(CALL_ID, SHARED_TOOL, json!({})),
                ],
                ..Default::default()
            },
        ]);
        snapshot.frame = Some(Arc::new(StoredFrame::new(
            FORK_SYSTEM.into(),
            String::new(),
            Some(facts),
            mcp_tools,
        )));
        snapshot.tools = sent.then(|| SessionTools {
            model: FORK_SPEC.into(),
            wire: Arc::new(wire),
        });
        Origin::publish(snapshot)
    }

    async fn open_with(
        lua: &Lua,
        ctx: &ToolContext,
        perms: PluginPermissions,
        opts: &str,
    ) -> LuaResult<Pair<AnyUserData>> {
        lua.set_app_data(Arc::clone(ToolRegistry::global_arc()));
        let ctx = lua.create_userdata(LuaCtx::handler(ctx)).unwrap();
        let opts = lua.load(format!("return {{ {opts} }}")).eval().unwrap();
        session(
            lua.clone(),
            Arc::from(PLUGIN),
            perms,
            LuaEither::Left(ctx.borrow().unwrap()),
            Some(opts),
        )
        .await
    }

    async fn open_fork(lua: &Lua, ctx: &ToolContext, origin: &Origin, opts: &str) -> AnyUserData {
        let opts = format!("fork = '{}', {opts}", origin.id);
        let (sess, error) = open_with(lua, ctx, PluginPermissions::trusted(), &opts)
            .await
            .unwrap();
        assert!(error.is_none(), "{error:?}");
        sess.unwrap()
    }

    /// The request lists all of these, so only dispatch keeps a fork to what
    /// its plugin asked and paid for.
    #[test_case("", SHARED_TOOL, true ; "tool_of_its_audience")]
    #[test_case("", MAIN_ONLY_TOOL, false ; "main_only_tool")]
    #[test_case("only = { 'fork_main_only' }", MAIN_ONLY_TOOL, false ; "only_does_not_widen_the_audience")]
    #[test_case("only = {}", SHARED_TOOL, false ; "nothing_allowed")]
    #[test_case("", LATE_MCP_WIRE, false ; "mcp_left_off")]
    #[test_case("mcp = true, only = {}", LATE_MCP_WIRE, true ; "mcp_turned_on")]
    #[tokio::test]
    async fn a_fork_runs_only_what_it_may(opts: &str, tool: &str, runs: bool) {
        let lua = Lua::new();
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        let origin = origin_chat(&mut ctx, true);
        let mut calling = response(FIRST_REPLY, StopReason::ToolUse);
        calling
            .message
            .content
            .push(ContentBlock::tool_use(REQUEST_ID, tool, json!({})));
        let replies = [calling, response(CHILD_RESPONSE, StopReason::EndTurn)];
        ctx.provider = Arc::new(ResponseProvider(AsyncMutex::new(replies.into())));
        let sess = open_fork(&lua, &ctx, &origin, opts).await;

        assert_eq!(
            prompt_text(&lua, &sess).await,
            (Some(CHILD_RESPONSE.to_owned()), None)
        );
        let result = session_state(&sess, |state| {
            state
                .history
                .as_slice()
                .iter()
                .flat_map(|m| &m.content)
                .find_map(|block| match block {
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        ..
                    } if tool_use_id == REQUEST_ID => Some(content.clone()),
                    _ => None,
                })
                .unwrap()
        });
        assert_eq!(
            result.contains(tool_dispatch::NOT_CALLABLE_HERE),
            !runs,
            "{result}"
        );
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();
    }

    /// The late server sits after `tool_search` in the origin's array, where a
    /// rebuilt one would not put it.
    #[test_case("" ; "without_mcp")]
    #[test_case("mcp = true" ; "with_mcp")]
    #[tokio::test]
    async fn a_fork_goes_on_from_the_exact_request_of_its_origin(opts: &str) {
        let lua = Lua::new();
        let (mut ctx, mut requests) = scripted_ctx();
        let origin = origin_chat(&mut ctx, true);
        let sess = open_fork(&lua, &ctx, &origin, opts).await;
        prompt_text(&lua, &sess).await;
        prompt_text(&lua, &sess).await;
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();

        let first = requests.recv().await.unwrap();
        assert_eq!(first.system, FORK_SYSTEM);
        assert_eq!(first.tools, *origin.snapshot.tools.as_ref().unwrap().wire);
        let (kept, added) = first.messages.split_at(origin.snapshot.messages.len());
        assert_eq!(kept, origin.snapshot.messages.as_slice());
        assert_eq!(
            added[0].content,
            [ContentBlock::tool_result(CALL_ID, UNAVAILABLE_RESULT, true)]
        );
        assert!(
            added.iter().any(Message::is_context_update),
            "the fork never heard that its cwd is not the one in the prompt"
        );
        assert_append_only(&first, &requests.recv().await.unwrap());
        assert!(
            Arc::ptr_eq(&origin.mirror.load().messages, &origin.snapshot.messages),
            "the fork wrote to its origin"
        );
    }

    #[tokio::test]
    async fn a_fork_of_a_chat_in_plan_mode_stays_in_it() {
        let lua = Lua::new();
        let (mut ctx, mut requests) = scripted_ctx();
        let chat = origin_chat(&mut ctx, true).snapshot;
        let mut messages = chat.messages.to_vec();
        messages.push(Message::context_update(
            FORK_PLAN.into(),
            FactsUpdate {
                plan: Some(PlanChange::Entered(FORK_PLAN.into())),
                ..FactsUpdate::default()
            },
        ));
        let mut planning = HistorySnapshot::new(messages);
        planning.frame = chat.frame.clone();
        planning.tools = chat.tools.clone();
        let origin = Origin::publish(planning);

        let sess = open_fork(&lua, &ctx, &origin, "").await;
        prompt_text(&lua, &sess).await;
        let mode = session_state(&sess, |state| state.mode.clone());
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();

        assert_eq!(mode, AgentMode::Plan(FORK_PLAN.into()));
        let request = requests.recv().await.unwrap();
        let told = request
            .messages
            .iter()
            .filter_map(Message::facts_update)
            .filter(|update| update.plan.is_some())
            .count();
        assert_eq!(told, 1, "the fork was told that plan mode changed");
    }

    /// With no cache to share, the fork gets an array of its own, and the
    /// signatures bound to the old one go.
    #[test_case(false, "", &[SHARED_TOOL] ; "resumed_origin")]
    #[test_case(true, "local_tools = { extra = { description = 'x', input_schema = { type = 'object' }, handler = function() return 'x' end } }", &[SHARED_TOOL, EXTRA_TOOL] ; "tool_of_its_own")]
    #[tokio::test]
    async fn a_fork_without_a_cache_lists_only_what_it_may_run(
        sent: bool,
        opts: &str,
        expected: &[&str],
    ) {
        let lua = Lua::new();
        let (mut ctx, mut requests) = scripted_ctx();
        let origin = origin_chat(&mut ctx, sent);
        let opts = format!("only = {{ '{MAIN_ONLY_TOOL}', '{SHARED_TOOL}' }}, {opts}");
        let sess = open_fork(&lua, &ctx, &origin, &opts).await;
        prompt_text(&lua, &sess).await;
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();

        let request = requests.recv().await.unwrap();
        assert_eq!(request.system, FORK_SYSTEM);
        let listed: Vec<&str> = request
            .tools
            .as_array()
            .unwrap()
            .iter()
            .map(|def| def["name"].as_str().unwrap())
            .collect();
        assert_eq!(listed, expected);
        assert_eq!(texts(&request.messages).first(), Some(&FORK_QUESTION));
        assert!(matches!(
            request.messages[1].content[0],
            ContentBlock::Thinking {
                signature: None,
                ..
            }
        ));
    }

    /// The chat's tools cost everything here, and a plugin that wants a text
    /// answer must not pay for them.
    #[tokio::test]
    async fn a_fork_pays_only_for_what_it_may_run() {
        let lua = Lua::new();
        let (mut ctx, _requests) = scripted_ctx();
        let origin = origin_chat(&mut ctx, true);
        let fork = format!("fork = '{}'", origin.id);
        let nothing = PluginPermissions::denied();
        let mut reader = nothing.clone();
        reader.set(Permission::SessionRead, true);

        assert!(open_with(&lua, &ctx, nothing, &fork).await.is_err());

        let (_, error) = open_with(&lua, &ctx, reader.clone(), &fork).await.unwrap();
        let error = error.unwrap();
        assert!(error.starts_with(UNPAID_REACH_ERR), "{error}");
        assert!(error.contains(SHARED_TOOL), "{error}");
        assert!(!error.contains(MAIN_ONLY_TOOL), "{error}");

        let (sess, error) = open_with(&lua, &ctx, reader, &format!("{fork}, only = {{}}"))
            .await
            .unwrap();
        assert!(error.is_none(), "{error:?}");
        close(lua.clone(), sess.unwrap().borrow().unwrap(), None)
            .await
            .unwrap();
    }

    #[test_case("fork = id, checkpoint = saved", FORK_CONFLICT_ERR ; "with_checkpoint")]
    #[test_case("fork = id, tools = {}", FORK_CONFLICT_ERR ; "with_tools")]
    #[test_case("fork = id, system = 'be brief'", FORK_CONFLICT_ERR ; "with_system")]
    #[test_case("only = {}", ONLY_WITHOUT_FORK_ERR ; "only_without_fork")]
    #[test_case("fork = gone", NOT_LIVE_ERR ; "not_live")]
    #[test_case("fork = empty", FORK_EMPTY_ERR ; "no_messages")]
    #[test_case("fork = imported", FORK_NO_PROMPT_ERR ; "no_system_prompt_yet")]
    #[tokio::test]
    async fn a_bad_fork_is_an_error_pair(opts: &str, expected: &str) {
        let lua = Lua::new();
        let (mut ctx, _requests) = scripted_ctx();
        let origin = origin_chat(&mut ctx, true);
        let empty = Origin::publish(HistorySnapshot::new(Vec::new()));
        let globals = lua.globals();
        globals.set("id", origin.id.to_string()).unwrap();
        globals.set("empty", empty.id.to_string()).unwrap();
        let mut imported = HistorySnapshot::new(origin.snapshot.messages.to_vec());
        imported.frame = Some(Arc::new(StoredFrame::facts_only(PromptFacts::default())));
        let imported = Origin::publish(imported);
        globals.set("imported", imported.id.to_string()).unwrap();
        globals.set("gone", MakiId::generate().to_string()).unwrap();
        globals
            .set("saved", SessionCheckpoint(Arc::clone(&origin.snapshot)))
            .unwrap();

        let (sess, error) = open_with(&lua, &ctx, PluginPermissions::trusted(), opts)
            .await
            .unwrap();

        assert!(sess.is_none());
        let error = error.unwrap();
        assert!(error.starts_with(expected), "{error}");
    }

    /// The origin's model does not resolve, so opening shows which one the
    /// fork picked.
    #[test_case(None, false ; "the_origins_by_default")]
    #[test_case(Some(FORK_SPEC), true ; "the_one_it_names")]
    #[tokio::test]
    async fn a_fork_picks_its_model(model_spec: Option<&str>, opens: bool) {
        let lua = Lua::new();
        let (mut ctx, _requests) = scripted_ctx();
        let mut snapshot = HistorySnapshot::clone(&origin_chat(&mut ctx, true).snapshot);
        snapshot.tools.as_mut().unwrap().model = STALE_SPEC.into();
        let origin = Origin::publish(snapshot);
        let model_spec =
            model_spec.map_or_else(String::new, |spec| format!("model_spec = '{spec}'"));
        let opts = format!("fork = '{}', {model_spec}", origin.id);

        let (sess, error) = open_with(&lua, &ctx, PluginPermissions::trusted(), &opts)
            .await
            .unwrap();

        assert_eq!(sess.is_some(), opens, "{error:?}");
    }

    #[tokio::test]
    async fn a_prompt_reports_what_the_cache_served() {
        let lua = Lua::new();
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(PARENT_ID));
        let reply = StreamResponse {
            usage: TokenUsage {
                input: 100,
                output: 20,
                cache_creation: 500,
                cache_read: 900,
                cost: None,
            },
            ..response(CHILD_RESPONSE, StopReason::EndTurn)
        };
        ctx.provider = Arc::new(ResponseProvider(AsyncMutex::new([reply].into())));
        let sess = native_session(&lua, &ctx).await;

        let (tbl, error) = prompt(
            lua.clone(),
            sess.borrow().unwrap(),
            SESSION_PROMPT.into(),
            None,
        )
        .await
        .unwrap();
        close(lua.clone(), sess.borrow().unwrap(), None)
            .await
            .unwrap();

        assert!(error.is_none(), "{error:?}");
        let tbl = tbl.unwrap();
        let reported = [
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ]
        .map(|key| tbl.get::<u64>(key).unwrap());
        assert_eq!(reported, [1500, 20, 900, 500]);
    }

    /// The task table, called as a model call of the chat reading `mailbox`.
    fn install_task_table(lua: &Lua, mailbox: &SessionMailbox) {
        let task = create_task_table(lua, None, &PluginPermissions::trusted()).unwrap();
        lua.globals().set("task", task).unwrap();
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(PEEK_CALL_ID));
        ctx.mailbox = Some(mailbox.clone());
        let ctx = lua.create_userdata(LuaCtx::handler(&ctx)).unwrap();
        lua.globals().set("ctx", ctx).unwrap();
    }

    async fn peek(
        lua: &Lua,
        id: &str,
        last: Option<usize>,
    ) -> mlua::Result<(Option<Vec<String>>, Option<String>)> {
        lua.globals().set("id", id)?;
        lua.globals().set("last", last)?;
        lua.load(PEEK_TEXTS).eval_async().await
    }
}
