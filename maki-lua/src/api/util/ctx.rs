use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use maki_agent::agent::tool_dispatch::silent_mutation_check;
use maki_agent::cancel::CancelToken;
use maki_agent::tools::{
    Deadline, FileKey, MAIN_TASK_ID, ToolAudience, ToolContext, ToolLive, ToolOutputMode,
};
use maki_agent::{AgentEvent, AgentSeed, TaskLabel, ToolPart};
use maki_config::{AgentConfig, ToolOutputLines};
use maki_storage::id::{MakiId, SessionRef};
use mlua::{
    AnyUserData, Function, LuaSerdeExt, MultiValue, Table, UserData, UserDataMethods,
    Value as LuaValue,
};
use tokio::sync::oneshot;
use tokio::task::spawn_blocking;

use crate::api::tool::{LuaOutputFormat, ToolCallReply, extract_format};
use crate::api::ui::buf::BufHandle;
use crate::api::util::convert::{TableExt, json_to_lua};
use crate::api::util::pair::{Pair, err_pair, pair};
use crate::background::BackgroundTasks;
use crate::runtime::{
    MoveOutcome, RestoreReason, SUBAGENT_SELF_MOVE_MSG, TaskHandle, active_task, lock_cell,
    move_self,
};

const DEADLINE_ALREADY_SET_MSG: &str = "ctx:set_deadline() already called";
const WRITE_TOOL: &str = "write";
const BACKGROUND_HOOK_ALREADY_SET_MSG: &str = "ctx:on_background() already called";
const NOT_A_MODEL_CALL_MSG: &str =
    "on_background: only the handler of a model's tool call can move to the background";
/// Model-facing: bash and task quote it when `background = true` cannot be
/// honoured.
const NESTED_CALL_MSG: &str = "background is ignored for a call inside batch or another \
     tool; call the tool directly to run it in the background";
const NO_BACKGROUND_HOOK_MSG: &str = "set_movable: call ctx:on_background() first";
const NO_BACKGROUND_HOOK_FOR_MOVE_MSG: &str = "background: call ctx:on_background() first";
const NESTED_PARTS_MSG: &str =
    "set_parts: only a model's own call is a task, a call nested in another has no parts";
const PART_STATUS_ERR: &str =
    "set_parts: status must be \"working\", \"done\", \"error\" or \"cancelled\"";
const NOT_MOVED_PART_MSG: &str = "report_part: the call has not moved to the background";
const NO_PART_NOW_MSG: &str =
    "report_part: the call stopped or replied, or nothing waits on it any more";
const EXPIRE_BACKGROUND: &str = "background";
const EXPIRE_TIMEOUT: &str = "timeout";

/// What `ctx:set_deadline` does when the deadline passes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeadlineExpire {
    Timeout,
    /// Move the call to the background instead, falling back to a timeout
    /// when it cannot move.
    Background,
}

impl DeadlineExpire {
    fn parse(opts: Option<&Table>) -> mlua::Result<Self> {
        let Some(opts) = opts else {
            return Ok(Self::Timeout);
        };
        match opts.opt::<String>("expire")?.as_deref() {
            None | Some(EXPIRE_TIMEOUT) => Ok(Self::Timeout),
            Some(EXPIRE_BACKGROUND) => Ok(Self::Background),
            Some(other) => Err(mlua::Error::runtime(format!(
                "set_deadline: unknown expire {other:?}, expected \"{EXPIRE_TIMEOUT}\" or \"{EXPIRE_BACKGROUND}\""
            ))),
        }
    }
}

/// Tells whoever draws the call whether a Ctrl+B press would move it now: the
/// row's hint for a top-level call, the calling tool for a nested one. A row
/// the press cannot move gets no hint at all.
fn announce_movable(handle: &TaskHandle, agent: &AgentContext, movable: bool) {
    let (live, sink) = {
        let cell = lock_cell(handle);
        (cell.live.clone(), cell.live_sink.clone())
    };
    if let Some(live) = live {
        if could_move(agent) {
            let _ = live.event_tx.send(AgentEvent::ToolMovable {
                id: live.tool_use_id,
                movable,
            });
        }
    } else if let Some(sink) = sink {
        let _ = sink.send(ToolLive::Movable(movable));
    }
}

/// What the runtime asks before a move: a run to report to, and a live chat
/// whose task tabs show the work.
fn could_move(agent: &AgentContext) -> bool {
    agent.mailbox.is_some()
        && agent
            .session_id
            .as_ref()
            .is_some_and(|session| AgentSeed::live(session.id()).is_some())
}

fn send_live_buf(lua: &mlua::Lua, buf: &mlua::AnyUserData) -> mlua::Result<()> {
    let shared = buf.borrow::<BufHandle>().map(|h| Arc::clone(&h.buf))?;
    let task = active_task(lua);
    let (live, sink) = {
        let mut cell = lock_cell(&task);
        cell.root_buf = Some(Arc::clone(&shared));
        (cell.live.clone(), cell.live_sink.clone())
    };
    if let Some(live) = live {
        let _ = live.event_tx.send(maki_agent::AgentEvent::LiveToolBuf {
            id: live.tool_use_id.clone(),
            body: Arc::clone(&shared),
        });
    }
    if let Some(sink) = sink {
        let _ = sink.send(ToolLive::Buf(shared));
    }
    Ok(())
}

/// Captured snapshot of the parent `ToolContext`. Per-call state (deadline,
/// output lines) is reset so child calls start clean. The instruction handles
/// stay: a nested call is still the same session and the same model call.
///
/// Routing state is kept verbatim, `local_tools` included: a name a Lua tool
/// dispatches must land where the same name lands when the model calls it, or
/// shadowing quietly inverts for nested calls. A child session does not inherit
/// them anyway, `session()` always sets its own.
#[derive(Clone)]
pub(crate) struct AgentContext(ToolContext);

impl From<&ToolContext> for AgentContext {
    fn from(ctx: &ToolContext) -> Self {
        let mut c = ctx.clone();
        c.deadline = Deadline::default();
        c.tool_output_lines = ToolOutputLines::default();
        Self(c)
    }
}

impl Deref for AgentContext {
    type Target = ToolContext;
    fn deref(&self) -> &ToolContext {
        &self.0
    }
}

impl AgentContext {
    /// Drops `tool_use_id` so an inner tool never emits UI events under the
    /// outer call's id, and `live_sink` so a grandchild never streams into
    /// a sink meant for its parent.
    pub(crate) fn to_tool_context(&self) -> ToolContext {
        let mut c = self.0.clone();
        c.tool_use_id = None;
        c.live_sink = None;
        c
    }
}

/// One ctx type for handler, `start`, and restore invocations. Each kind's
/// capabilities live in its `Caps` variant, so a capability exists exactly
/// when its data does. Methods a kind lacks return `(nil, err)` instead of
/// not existing, so callers can probe without pcall.
pub(crate) struct LuaCtx {
    caps: Caps,
    pub(crate) cancel: CancelToken,
    tool_output_lines: ToolOutputLines,
    /// Which chat the run serves, see [`ToolContext::session_id`] and
    /// [`ToolContext::task_id`]. Restore takes both from the chat being
    /// re-rendered.
    session_id: Option<SessionRef>,
    task_id: Option<Arc<str>>,
    pub(crate) finish_tx: Mutex<Option<oneshot::Sender<ToolCallReply>>>,
}

enum Caps {
    Handler {
        agent: Box<AgentContext>,
    },
    /// `start` runs before permission checks: it reads config and publishes
    /// previews, but dispatching tools is structurally impossible.
    Start {
        config: Box<AgentConfig>,
        workflow: bool,
        audience: ToolAudience,
        output_mode: ToolOutputMode,
    },
    Restore {
        state: Option<serde_json::Value>,
        reason: RestoreReason,
    },
}

/// What a restore run knows about the call it re-renders: the host fills it
/// from a `RestoreItem`, batch from the plain table it hands its children.
#[derive(Default)]
pub(crate) struct RestoreCtx {
    pub(crate) tool_output_lines: ToolOutputLines,
    pub(crate) state: Option<serde_json::Value>,
    pub(crate) session_id: Option<SessionRef>,
    pub(crate) task_id: Option<Arc<str>>,
    pub(crate) reason: RestoreReason,
}

impl LuaCtx {
    fn new(ctx: &ToolContext, caps: Caps) -> Self {
        Self {
            caps,
            cancel: ctx.cancel.clone(),
            tool_output_lines: ctx.tool_output_lines,
            session_id: ctx.session_id.clone(),
            task_id: ctx.task_id.clone(),
            finish_tx: Mutex::default(),
        }
    }

    pub(crate) fn handler(ctx: &ToolContext) -> Self {
        Self::new(
            ctx,
            Caps::Handler {
                agent: Box::new(AgentContext::from(ctx)),
            },
        )
    }

    pub(crate) fn start(ctx: &ToolContext) -> Self {
        Self::new(
            ctx,
            Caps::Start {
                config: Box::new(ctx.config.clone()),
                workflow: ctx.workflow,
                audience: ctx.audience,
                output_mode: ctx.output_mode,
            },
        )
    }

    pub(crate) fn restore(ctx: RestoreCtx) -> Self {
        Self {
            caps: Caps::Restore {
                state: ctx.state,
                reason: ctx.reason,
            },
            cancel: CancelToken::none(),
            tool_output_lines: ctx.tool_output_lines,
            session_id: ctx.session_id,
            task_id: ctx.task_id,
            finish_tx: Mutex::default(),
        }
    }

    pub(crate) fn session(&self) -> Option<MakiId> {
        self.session_id.as_ref().map(SessionRef::id)
    }

    /// Dispatch capability: only handler ctxs can call `maki.agent.*`.
    pub(crate) fn agent(&self) -> Option<&AgentContext> {
        match &self.caps {
            Caps::Handler { agent } => Some(agent),
            _ => None,
        }
    }

    fn config(&self) -> Option<&AgentConfig> {
        match &self.caps {
            Caps::Handler { agent } => Some(&agent.config),
            Caps::Start { config, .. } => Some(config),
            Caps::Restore { .. } => None,
        }
    }

    fn workflow(&self) -> Option<bool> {
        match &self.caps {
            Caps::Handler { agent } => Some(agent.workflow),
            Caps::Start { workflow, .. } => Some(*workflow),
            Caps::Restore { .. } => None,
        }
    }

    fn audience(&self) -> Option<ToolAudience> {
        match &self.caps {
            Caps::Handler { agent } => Some(agent.audience),
            Caps::Start { audience, .. } => Some(*audience),
            Caps::Restore { .. } => None,
        }
    }

    fn restore_reason(&self) -> Option<RestoreReason> {
        match &self.caps {
            Caps::Restore { reason, .. } => Some(*reason),
            _ => None,
        }
    }

    fn output_mode(&self) -> ToolOutputMode {
        match &self.caps {
            Caps::Handler { agent } => agent.output_mode,
            Caps::Start { output_mode, .. } => *output_mode,
            Caps::Restore { .. } => ToolOutputMode::Compact,
        }
    }

    fn task_id(&self) -> &str {
        self.task_id.as_deref().unwrap_or(MAIN_TASK_ID)
    }

    fn state(&self) -> Option<&serde_json::Value> {
        match &self.caps {
            Caps::Restore { state, .. } => state.as_ref(),
            _ => None,
        }
    }

    fn kind(&self) -> &'static str {
        match self.caps {
            Caps::Handler { .. } => "handler",
            Caps::Start { .. } => "start",
            Caps::Restore { .. } => "restore",
        }
    }

    pub(crate) fn cap_err(&self, method: &str) -> String {
        format!("{method} not available in {} ctx", self.kind())
    }

    pub(crate) fn cap_err_pair<T>(&self, method: &str) -> Pair<T> {
        (None, Some(self.cap_err(method)))
    }
}

impl UserData for LuaCtx {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("cancelled", |_, this, ()| Ok(this.cancel.is_cancelled()));

        methods.add_method("output_mode", |_, this, ()| Ok(this.output_mode().as_str()));

        methods.add_method("workflow", |_, this, ()| {
            let Some(workflow) = this.workflow() else {
                return Ok(this.cap_err_pair("workflow"));
            };
            Ok((Some(workflow), None))
        });

        methods.add_method("audience", |_, this, ()| {
            let Some(audience) = this.audience() else {
                return Ok(this.cap_err_pair("audience"));
            };
            Ok((Some(audience.name().unwrap_or("main").to_string()), None))
        });

        // The session that called this tool, or whose transcript a restore
        // re-renders, which under concurrent sessions is not always the
        // focused one `maki.session.current()` reports. Nil when the run has
        // no session, as in the `maki index` one-shot.
        methods.add_method("session_id", |_, this, ()| {
            Ok(this.session_id.as_ref().map(|id| id.id().to_string()))
        });

        methods.add_method("task_id", |_, this, ()| Ok(this.task_id().to_owned()));

        // The calling agent's own context: tokens in use and the window,
        // snapshotted when the run built this call's context. A subagent
        // fills its own window, so it must never gauge its room against
        // the parent session's.
        methods.add_method("context_usage", |lua, this, ()| {
            let Some(agent) = this.agent() else {
                return Ok(this.cap_err_pair("context_usage"));
            };
            let usage = lua.create_table()?;
            usage.set("size", agent.context_size)?;
            usage.set("window", agent.model.context_window)?;
            Ok((Some(usage), None))
        });

        // The calling agent's own model spec, `provider/id`, as this run
        // resolved it. A subagent reports the model it actually runs with,
        // never the focused session's. Outside a handler, as in `start` and
        // restore, it returns `(nil, err)`.
        methods.add_method("model_spec", |_, this, ()| {
            let Some(agent) = this.agent() else {
                return Ok(this.cap_err_pair("model_spec"));
            };
            Ok((Some(agent.model.spec()), None))
        });

        methods.add_method("tool_use_id", |_, this, ()| {
            Ok(this.agent().and_then(|agent| agent.tool_use_id.clone()))
        });

        methods.add_method("restore_reason", |_, this, ()| {
            let Some(reason) = this.restore_reason() else {
                return Ok(this.cap_err_pair("restore_reason"));
            };
            Ok((Some(<&str>::from(reason)), None))
        });

        methods.add_method("live_buf", |lua, this, buf: mlua::AnyUserData| {
            if matches!(this.caps, Caps::Restore { .. }) {
                return Ok(this.cap_err_pair("live_buf"));
            }
            send_live_buf(lua, &buf)?;
            Ok((Some(true), None))
        });

        methods.add_method("config", |lua, this, args: MultiValue| {
            let Some(config) = this.config() else {
                return Ok(this.cap_err_pair("config"));
            };
            let config_val = lua.to_value(config)?;
            if args.is_empty() {
                return Ok((Some(config_val), None));
            }
            let key: String = lua.from_value(args[0].clone())?;
            let default = args.get(1).cloned().unwrap_or(LuaValue::Nil);
            let val = match config_val {
                LuaValue::Table(ref tbl) => {
                    let val = tbl.raw_get::<LuaValue>(key.as_str())?;
                    if matches!(val, LuaValue::Nil) {
                        default
                    } else {
                        val
                    }
                }
                _ => default,
            };
            Ok((Some(val), None))
        });

        methods.add_method("tool_output_lines", |lua, this, ()| {
            lua.to_value(&this.tool_output_lines)
        });

        methods.add_method("state", |lua, this, ()| match this.state() {
            Some(v) => json_to_lua(lua, v),
            None => Ok(LuaValue::Nil),
        });

        methods.add_method(
            "on_background",
            |lua, this, hook: Function| -> mlua::Result<Pair<bool>> {
                let Some(agent) = this.agent() else {
                    return Ok(this.cap_err_pair("on_background"));
                };
                let Some(call) = &agent.call else {
                    return Ok(err_pair(NOT_A_MODEL_CALL_MSG));
                };
                let handle = active_task(lua);
                {
                    let cell = lock_cell(&handle);
                    if !cell.call.as_ref().is_some_and(|own| Arc::ptr_eq(own, call)) {
                        return Ok(err_pair(NOT_A_MODEL_CALL_MSG));
                    }
                    if cell.background_hook.is_some() {
                        return Err(mlua::Error::runtime(BACKGROUND_HOOK_ALREADY_SET_MSG));
                    }
                }
                // Made outside the lock: allocating can run the GC, and a
                // finalizer may want the same cell.
                let key = lua.create_registry_value(hook)?;
                lock_cell(&handle).background_hook = Some(Arc::new(key));
                announce_movable(&handle, agent, true);
                Ok((Some(true), None))
            },
        );

        // A hook that would decline right now (a batch waiting on an edit)
        // hides the hint until it would accept again.
        methods.add_method("set_movable", |lua, this, movable: bool| {
            let Some(agent) = this.agent() else {
                return Ok(this.cap_err_pair("set_movable"));
            };
            let handle = active_task(lua);
            if lock_cell(&handle).background_hook.is_none() {
                return Ok(err_pair(NO_BACKGROUND_HOOK_MSG));
            }
            announce_movable(&handle, agent, movable);
            Ok((Some(true), None))
        });

        // Parts hang under the model's own call, the only call with a tab in
        // `/tasks`. A nested call has no tab, so it gets an error instead.
        methods.add_method("set_parts", |lua, this, parts: Vec<Table>| {
            let Some(agent) = this.agent() else {
                return Ok(this.cap_err_pair("set_parts"));
            };
            let Some(id) = agent.tool_use_id.clone() else {
                return Ok(err_pair(NESTED_PARTS_MSG));
            };
            let parts = parts
                .iter()
                .map(|part| {
                    Ok(ToolPart {
                        id: part.get::<String>("id")?,
                        name: part.get::<String>("name")?,
                        tool: part.get::<String>("tool")?.into(),
                        status: lua
                            .from_value(part.get::<LuaValue>("status")?)
                            .map_err(|_| mlua::Error::runtime(PART_STATUS_ERR))?,
                        body: part
                            .opt::<AnyUserData>("body")?
                            .map(|body| body.borrow::<BufHandle>().map(|h| Arc::clone(&h.buf)))
                            .transpose()?,
                    })
                })
                .collect::<mlua::Result<Vec<_>>>()?;
            let _ = agent.event_tx.send(AgentEvent::ToolParts { id, parts });
            Ok((Some(true), None))
        });

        // The call moves itself through its own `on_background` hook, as if
        // the user pressed Ctrl+B. Gated on the plugin's `agent` permission
        // by the runtime.
        methods.add_async_method("background", |lua, this, ()| async move {
            let Some(agent) = this.agent() else {
                return Ok(this.cap_err_pair("background"));
            };
            if agent.task_id.is_some() {
                return Ok(err_pair(SUBAGENT_SELF_MOVE_MSG));
            }
            let Some(call) = agent.call.clone() else {
                return Ok(err_pair(NOT_A_MODEL_CALL_MSG));
            };
            // A nested call shares its parent's scope but has no id of its own.
            let Some(id) = agent.tool_use_id.clone() else {
                return Ok(err_pair(NESTED_CALL_MSG));
            };
            // Nothing may hold the ctx borrow across the wait: the hook runs
            // meanwhile and may call ctx methods.
            drop(this);
            let outcome = move_self(&lua, &id).await;
            // Moved by a Ctrl+B press, before or during the wait: done all
            // the same.
            if call.home().is_some() {
                return Ok((Some(true), None));
            }
            Ok(match outcome {
                MoveOutcome::Moved => (Some(true), None),
                MoveOutcome::NoHook => err_pair(NO_BACKGROUND_HOOK_FOR_MOVE_MSG),
                MoveOutcome::NotMovable(reason) => (None, Some(reason)),
            })
        });

        // In a moved call that runs other tools, a slow one should not hold
        // back a quick one, so each result can go to the model as it lands.
        methods.add_method("report_part", |lua, this, part: Table| {
            let Some(agent) = this.agent() else {
                return Ok(this.cap_err_pair("report_part"));
            };
            let Some(home) = agent.call.as_ref().and_then(|call| call.home()) else {
                return Ok(err_pair(NOT_MOVED_PART_MSG));
            };
            let tool: String = part.get("tool")?;
            let name: Option<String> = part.opt("name")?;
            let task: Option<String> = part.opt("task")?;
            let output: String = part.opt("output")?.unwrap_or_default();
            let failed = part.opt_bool("is_error").unwrap_or(false);
            let markdown = extract_format(&part) == LuaOutputFormat::Markdown;
            let label = TaskLabel::new(&tool, name.as_deref());
            let reported = BackgroundTasks::of(lua).report_part(
                &home.id,
                task.as_deref(),
                &label,
                failed,
                &output,
                markdown,
            );
            if !reported {
                return Ok(err_pair(NO_PART_NOW_MSG));
            }
            Ok((Some(true), None))
        });

        methods.add_method("backgrounded", |_, this, ()| {
            Ok(this
                .agent()
                .and_then(|agent| agent.call.as_ref())
                .is_some_and(|call| call.home().is_some()))
        });

        methods.add_method(
            "set_deadline",
            |lua, this, (secs, opts): (u64, Option<Table>)| {
                if !matches!(this.caps, Caps::Handler { .. }) {
                    return Ok(this.cap_err_pair("set_deadline"));
                }
                let expire = DeadlineExpire::parse(opts.as_ref())?;
                let handle = active_task(lua);
                let mut cell = lock_cell(&handle);
                if cell.deadline_secs.is_some() {
                    return Err(mlua::Error::runtime(DEADLINE_ALREADY_SET_MSG));
                }
                // Only a model call can move, anything else just times out.
                if cell.call.is_some() {
                    cell.deadline_expire = expire;
                }
                cell.deadline_secs = Some(secs);
                cell.deadline = Some(Instant::now() + Duration::from_secs(secs));
                cell.deadline_changed.send_replace(());
                Ok((Some(true), None))
            },
        );

        // The matching check before a write is not exposed: the dispatcher
        // runs it under the file lock for every tool declaring `mutable_path`,
        // and a handler-side copy would race its own sibling.
        //
        // Off the VM thread, because recording hashes the file and grep
        // records every file it matched.
        methods.add_async_method("record_read", |_, this, path: String| async move {
            let Some(agent) = this.agent() else {
                return Ok(this.cap_err_pair("record_read"));
            };
            let file_access = Arc::clone(&agent.file_access);
            spawn_blocking(move || file_access.record_read(&FileKey::new(Path::new(&path))))
                .await
                .map_err(mlua::Error::external)?;
            Ok((Some(true), None))
        });

        // A plugin that changes the disk itself has no tool call to hang a
        // prompt on, so this says yes only where the write tool would run
        // without asking anyone.
        methods.add_method("can_write", |_, this, path: String| {
            let Some(agent) = this.agent() else {
                return Ok(this.cap_err_pair("can_write"));
            };
            Ok(pair(
                silent_mutation_check(agent, WRITE_TOOL, &path).map(|()| true),
            ))
        });

        methods.add_async_method(
            "load_instructions",
            |_, this, dir_path: String| async move {
                let Some(agent) = this.agent() else {
                    return Ok(this.cap_err_pair("load_instructions"));
                };
                let loaded = agent.loaded_instructions.clone();
                let call = agent.call_instructions.clone();
                let files = Arc::clone(&agent.instruction_files);
                let blocks = spawn_blocking(move || {
                    let cwd = std::env::current_dir().unwrap_or_default();
                    let abs = resolve_abs_with_cwd(dir_path, &cwd);
                    maki_agent::find_subdirectory_instructions(&abs, &cwd, &loaded, &files)
                })
                .await
                .map_err(mlua::Error::external)?;
                call.record(blocks);
                Ok((Some(true), None))
            },
        );

        methods.add_method("is_instruction_file", |_, this, name: String| {
            Ok(this.agent().is_some_and(|agent| {
                maki_agent::is_instruction_file(&agent.instruction_files, &name)
            }))
        });

        methods.add_method("finish", |lua, this, val: LuaValue| {
            if !matches!(this.caps, Caps::Handler { .. }) {
                return Ok(this.cap_err_pair("finish"));
            }
            let tx = this
                .finish_tx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .ok_or_else(|| mlua::Error::runtime("ctx:finish() already called"))?;

            if let Some(buf) = crate::api::ui::buf::buf_from_reply(&val) {
                lock_cell(&active_task(lua)).root_buf = Some(buf);
            }
            let _ = tx.send(ToolCallReply::from_lua_value(lua, &val));
            Ok((Some(true), None))
        });
    }
}

fn resolve_abs_with_cwd(path: String, cwd: &Path) -> PathBuf {
    if Path::new(&path).is_absolute() {
        path.into()
    } else {
        cwd.join(&path)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use tokio::sync::mpsc::unbounded_channel;

    use maki_agent::tools::test_support::stub_ctx_with;
    use maki_agent::tools::{LocalTool, ToolAudience};
    use maki_agent::{AgentMode, InstructionBlock};
    use mlua::Lua;
    use test_case::test_case;

    use super::*;
    use crate::runtime::test_support::call_scope;
    use crate::runtime::{TaskCell, TaskScope};

    const TOOL_USE_ID: &str = "tu-1";
    const INSTRUCTION_PATH: &str = "/tmp/nested/AGENTS.md";
    const LOCAL_TOOL_NAME: &str = "sess_tool";
    /// Arbitrary ids are rejected: `SessionRef` parses base58 or a uuid.
    const SESSION_ID: &str = "01965087-4c71-7f00-8000-000000000000";
    const SUBAGENT_TASK_ID: &str = "toolu_task";
    const FINISH_REPLY: &str = "partial output";

    fn session_ref() -> SessionRef {
        SESSION_ID.parse().expect("valid session id")
    }

    fn populated_ctx() -> ToolContext {
        let mut ctx = stub_ctx_with(&AgentMode::Build, None, Some(TOOL_USE_ID));
        ctx.session_id = Some(session_ref());
        ctx.deadline = Deadline::after(Duration::from_secs(60));
        ctx.tool_output_lines = ToolOutputLines {
            bash: 999,
            ..ToolOutputLines::default()
        };
        assert!(
            !ctx.loaded_instructions
                .contains_or_insert(PathBuf::from(INSTRUCTION_PATH))
        );
        ctx.call_instructions.record(vec![InstructionBlock {
            path: INSTRUCTION_PATH.into(),
            content: String::new(),
        }]);
        let mut tools: HashMap<String, LocalTool> = HashMap::new();
        tools.insert(
            LOCAL_TOOL_NAME.into(),
            maki_agent::tools::local_tool(ToolAudience::MODEL, |_, _| {
                Box::pin(async { Ok(String::new()) })
            }),
        );
        ctx.local_tools = Arc::new(tools);
        ctx.live_sink = Some(unbounded_channel().0);
        ctx
    }

    #[test]
    fn finish_replies_while_the_ctx_is_borrowed() {
        let lua = Lua::new();
        let mut ctx = LuaCtx::handler(&populated_ctx());
        let (finish_tx, mut finish_rx) = oneshot::channel();
        ctx.finish_tx = Mutex::new(Some(finish_tx));
        let ctx = lua.create_userdata(ctx).unwrap();
        let held = ctx.borrow::<LuaCtx>().unwrap();

        let (finished, error): Pair<bool> = lua
            .load("local ctx, reply = ... return ctx:finish(reply)")
            .call((&ctx, FINISH_REPLY))
            .unwrap();
        drop(held);

        assert_eq!((finished, error), (Some(true), None));
        assert!(finish_rx.try_recv().is_ok());
    }

    /// `ctx:context_usage()` is the gauge and window of the agent that called
    /// the tool, snapshotted when its dispatch built the context.
    #[test]
    fn context_usage_reports_the_calling_agents_own_gauge() {
        const USED: u32 = 42_000;
        let mut tool_ctx = populated_ctx();
        tool_ctx.context_size = USED;
        let lua = Lua::new();
        let ctx = lua.create_userdata(LuaCtx::handler(&tool_ctx)).unwrap();

        let (usage, error): (Option<Table>, Option<String>) = lua
            .load("local ctx = ... return ctx:context_usage()")
            .call(&ctx)
            .unwrap();
        assert_eq!(error, None);
        let usage = usage.expect("a handler ctx has a gauge");
        let size: u32 = usage.get("size").unwrap();
        let window: u32 = usage.get("window").unwrap();
        assert_eq!(size, USED);
        assert_eq!(window, tool_ctx.model.context_window);
    }

    #[test]
    fn context_usage_is_a_capability_error_without_a_run() {
        let lua = Lua::new();
        let ctx = lua
            .create_userdata(LuaCtx::restore(RestoreCtx::default()))
            .unwrap();
        let (usage, error): (Option<Table>, Option<String>) = lua
            .load("local ctx = ... return ctx:context_usage()")
            .call(&ctx)
            .unwrap();
        assert!(usage.is_none());
        assert!(
            error
                .expect("a restore ctx has no gauge")
                .contains("context_usage")
        );
    }

    /// `ctx:model_spec()` is the `provider/id` of the agent that called the
    /// tool, so a subagent is credited with the model it actually runs with.
    #[test]
    fn model_spec_reports_the_calling_agents_own_model() {
        let tool_ctx = populated_ctx();
        let expected = tool_ctx.model.spec();
        let lua = Lua::new();
        let ctx = lua.create_userdata(LuaCtx::handler(&tool_ctx)).unwrap();

        let (spec, error): (Option<String>, Option<String>) = lua
            .load("local ctx = ... return ctx:model_spec()")
            .call(&ctx)
            .unwrap();
        assert!(error.is_none());
        assert_eq!(spec.as_deref(), Some(expected.as_str()));
    }

    #[test]
    fn model_spec_is_a_capability_error_without_a_run() {
        let lua = Lua::new();
        let ctx = lua
            .create_userdata(LuaCtx::restore(RestoreCtx::default()))
            .unwrap();
        let (spec, error): (Option<String>, Option<String>) = lua
            .load("local ctx = ... return ctx:model_spec()")
            .call(&ctx)
            .unwrap();
        assert!(spec.is_none());
        assert!(
            error
                .expect("a restore ctx has no model")
                .contains("model_spec")
        );
    }

    #[test]
    fn agent_context_keeps_tool_use_id_and_resets_per_call_state() {
        let agent = AgentContext::from(&populated_ctx());
        assert_eq!(agent.tool_use_id.as_deref(), Some(TOOL_USE_ID));
        assert_eq!(
            agent.session_id,
            Some(session_ref()),
            "the session owns the whole run, so it is not per-call state"
        );
        assert!(agent.deadline.at().is_none());
        assert_eq!(agent.tool_output_lines, ToolOutputLines::default());
        assert!(
            agent.local_tools.contains_key(LOCAL_TOOL_NAME),
            "a nested call must route names exactly like the model's own call"
        );
        assert!(
            agent
                .loaded_instructions
                .contains_or_insert(PathBuf::from(INSTRUCTION_PATH)),
            "session state, shared with nested calls"
        );
        assert_eq!(
            agent.call_instructions.take().len(),
            1,
            "per model call, shared with nested calls"
        );
    }

    #[test]
    fn agent_context_to_tool_context_drops_tool_use_id_and_sink() {
        let agent = AgentContext::from(&populated_ctx());
        assert!(
            agent.live_sink.is_some(),
            "the sink set by the caller must survive into AgentContext"
        );
        let inner = agent.to_tool_context();
        assert_eq!(inner.tool_use_id, None);
        assert!(inner.live_sink.is_none(), "sink must not be inherited");
        assert_eq!(agent.tool_use_id.as_deref(), Some(TOOL_USE_ID));
        assert_eq!(
            inner.session_id,
            Some(session_ref()),
            "a dispatched child runs in the same session, unlike tool_use_id"
        );
    }

    fn restore_ctx(ctx: &ToolContext) -> RestoreCtx {
        RestoreCtx {
            session_id: ctx.session_id.clone(),
            task_id: ctx.task_id.clone(),
            ..RestoreCtx::default()
        }
    }

    /// Restore has no `ToolContext`, so its session comes stamped on the item.
    #[test]
    fn session_id_reaches_every_ctx_kind() {
        let ctx = populated_ctx();
        for lua_ctx in [
            LuaCtx::handler(&ctx),
            LuaCtx::start(&ctx),
            LuaCtx::restore(restore_ctx(&ctx)),
        ] {
            assert_eq!(
                lua_ctx.session_id,
                Some(session_ref()),
                "{}",
                lua_ctx.kind()
            );
        }
    }

    #[test_case(None, MAIN_TASK_ID ; "session_owner")]
    #[test_case(Some(SUBAGENT_TASK_ID), SUBAGENT_TASK_ID ; "subagent")]
    fn task_id_reaches_every_ctx_kind(task_id: Option<&str>, expected: &str) {
        let mut ctx = populated_ctx();
        ctx.task_id = task_id.map(Arc::from);
        assert_eq!(LuaCtx::handler(&ctx).task_id(), expected);
        assert_eq!(LuaCtx::start(&ctx).task_id(), expected);
        assert_eq!(LuaCtx::restore(restore_ctx(&ctx)).task_id(), expected);
    }

    #[test]
    fn a_second_on_background_raises() {
        let lua = Lua::new();
        let (call, _run, _) = call_scope(false);
        let mut ctx = populated_ctx();
        ctx.call = Some(Arc::clone(&call));
        let mut cell = TaskCell::new(call.cancel().clone(), None, None);
        cell.call = Some(call);
        let scope = TaskScope::new(&lua, cell);
        let _active = scope.enter();
        let handler = lua.create_userdata(LuaCtx::handler(&ctx)).unwrap();

        let (ok, err): (bool, String) = lua
            .load(
                r#"
                local ctx = ...
                local hook = function() end
                ctx:on_background(hook)
                local ok, err = pcall(ctx.on_background, ctx, hook)
                return ok, tostring(err)
                "#,
            )
            .call(handler)
            .unwrap();

        assert!(!ok);
        assert!(err.contains(BACKGROUND_HOOK_ALREADY_SET_MSG), "{err}");
    }

    /// A plain-table ctx that names no reason must read as a rerender: side
    /// effects on load are opt-in, never the fallback.
    #[test]
    fn restore_reason_defaults_to_rerender_and_is_restore_only() {
        let ctx = populated_ctx();
        assert_eq!(
            LuaCtx::restore(RestoreCtx::default()).restore_reason(),
            Some(RestoreReason::Rerender)
        );
        assert_eq!(LuaCtx::handler(&ctx).restore_reason(), None);
        assert_eq!(LuaCtx::start(&ctx).restore_reason(), None);
    }
}
