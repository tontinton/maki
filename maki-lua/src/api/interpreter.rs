//! Runs Python in the monty sandbox with Lua fns as tools. Monty blocks on
//! a `spawn_blocking` thread. Stdout and tool-call batches share one FIFO
//! channel so ordering is preserved and cancellation (dropped channel) makes
//! the blocked thread unwind instead of leaking.
//!
//! A [`LuaSession`] is locked for the whole run, tool calls included, and a
//! second run waits for it. Dropping the handle never takes the lock, so the
//! collector cannot block on it. A cancel reaches the blocked thread only at
//! its next tool or file call, so a busy loop holds the session until its time
//! limit, and [`LuaSession::stopping`] says so.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use futures::future::join_all;
use maki_agent::cancel::CancelToken;
use maki_agent::tools::interpreter_bridge::build_tool_input;
use maki_interpreter::error::InterpreterError;
use maki_interpreter::runner::{self, FileFn, FileOp, Session, ToolFn};
use maki_interpreter::{AsyncResolver, PendingCall};
use maki_lua_macro::{lua_fn, lua_table};
use mlua::{
    AnyUserData, Function, IntoLuaMulti, Lua, MultiValue, Result as LuaResult, Table, UserData,
    UserDataMethods, Value as LuaValue,
};
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::{Mutex, OwnedMutexGuard, oneshot};
use tokio::task::{spawn_blocking, yield_now};

use crate::api::util::convert::{TableExt, json_to_lua, lua_tool_result, required};
use crate::api::util::pair::Pair;
use crate::plugin_permissions::{Permission, PluginPermissions, denied_error};
use crate::runtime::{TaskHandle, lock_cell};

const INTERPRETER_RUN: &str = "interpreter.run";
const INTERPRETER_SESSION: &str = "interpreter.session";
const BYTES_PER_MB: usize = 1024 * 1024;
const BRIDGE_CLOSED: &str = "tool bridge closed (cancelled)";
const FILE_OP_DENIED: &str = "not permitted in this sandbox";
/// A backlog of lines is ready on every recv, so the loop must yield on its
/// own or a chatty script holds the Lua thread until the watchdog kills it.
const LINES_PER_YIELD: usize = 256;

type CallResults = Vec<(u32, Result<Value, String>)>;
type FileResult = Result<String, String>;

pub(crate) const SESSION_DOCS: crate::docs::ModuleDoc = crate::docs::ModuleDoc {
    name: "maki.interpreter.Session",
    kind: crate::docs::DocKind::Class,
    desc: "A Python sandbox that keeps its globals between runs. Create one \
with `maki.interpreter.session()` and pass it to `maki.interpreter.run()` as \
`opts.session`. It lives in memory only, and is gone once nothing in Lua \
holds it.",
    fns: &[
        crate::docs::FnDoc {
            name: "kept_bytes",
            args: "",
            desc: "How many bytes the globals hold, which is what every later \
run starts with on its memory bill. The count is approximate.",
            params: &[],
            returns: "(integer?) Bytes kept, or nil while a run has the session.",
            guard: None,
            value: false,
            example: "local kept = session:kept_bytes()\n\
if kept and kept > 32 * 1024 * 1024 then print(\"getting full\") end",
        },
        crate::docs::FnDoc {
            name: "stopping",
            args: "",
            desc: "Whether a cancelled run still has the session. A script that \
calls no tool only stops at its time limit, and the next run would wait for \
it. Create a new session to go on without its globals.",
            params: &[],
            returns: "(boolean)",
            guard: None,
            value: false,
            example: "if session:stopping() then\n\
\x20 session = maki.interpreter.session({ max_memory_mb = 64 })\n\
end",
        },
    ],
};

#[derive(Clone)]
struct LuaSession {
    session: Arc<Mutex<Session>>,
    /// The cancel token of the last run that got the session.
    holder: Arc<StdMutex<CancelToken>>,
}

impl LuaSession {
    fn new(session: Session) -> Self {
        Self {
            session: Arc::new(Mutex::new(session)),
            holder: Arc::new(StdMutex::new(CancelToken::none())),
        }
    }

    async fn acquire(self, cancel: &CancelToken) -> Result<OwnedMutexGuard<Session>, String> {
        let session = cancel.race(self.session.lock_owned()).await?;
        *self.holder.lock().unwrap_or_else(PoisonError::into_inner) = cancel.clone();
        Ok(session)
    }

    fn stopping(&self) -> bool {
        self.session.try_lock().is_err()
            && self
                .holder
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_cancelled()
    }
}

impl UserData for LuaSession {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("kept_bytes", |_, this, ()| {
            Ok(this
                .session
                .try_lock()
                .ok()
                .map(|session| session.kept_bytes()))
        });
        methods.add_method("stopping", |_, this, ()| Ok(this.stopping()));
    }
}

enum BridgeMsg {
    Line(String),
    Calls(Vec<PendingCall>, oneshot::Sender<CallResults>),
    File(FileOp, oneshot::Sender<FileResult>),
}

fn forward_calls(
    tx: &UnboundedSender<BridgeMsg>,
    calls: Vec<PendingCall>,
) -> Result<CallResults, InterpreterError> {
    let (reply_tx, reply_rx) = oneshot::channel();
    tx.send(BridgeMsg::Calls(calls, reply_tx))
        .map_err(|_| InterpreterError::Runtime(BRIDGE_CLOSED.into()))?;
    reply_rx
        .blocking_recv()
        .map_err(|_| InterpreterError::Runtime(BRIDGE_CLOSED.into()))
}

async fn call_lua_file_fn(
    f: Option<&Function>,
    args: impl IntoLuaMulti,
) -> Result<MultiValue, String> {
    let Some(f) = f else {
        return Err(FILE_OP_DENIED.to_owned());
    };
    f.call_async::<MultiValue>(args)
        .await
        .map_err(|e| e.to_string())
}

/// Every callback but `read` may answer `(true)` or pass on what a tool call
/// returned. `read` must give content, or `(true)` would pass for an empty file.
fn file_ack(values: MultiValue) -> FileResult {
    match values.front() {
        Some(LuaValue::Boolean(true)) => Ok(String::new()),
        _ => lua_tool_result(values).map(|_| String::new()),
    }
}

async fn call_lua_tool(lua: Lua, f: Option<Function>, pc: &PendingCall) -> Result<Value, String> {
    let Some(f) = f else {
        return Err("unknown tool".to_owned());
    };
    let input = build_tool_input(&pc.args, &pc.kwargs)?;
    let arg = json_to_lua(&lua, &input).map_err(|e| e.to_string())?;
    let values = f
        .call_async::<MultiValue>(arg)
        .await
        .map_err(|e| e.to_string())?;
    lua_tool_result(values).map(Value::String)
}

/// Run Python code in a sandboxed interpreter with memory and time limits.
/// Stdout lines are streamed to your {on_output} callback as they are produced.
/// If the Python code calls tools, those calls are dispatched to the Lua
/// functions you provide in {opts}.tools.
///
/// The result table has optional fields: `stdout` (string, trimmed combined
/// output) and `output` (string, the final expression value). On error, the
/// table is empty and the second return value is the error message.
///
/// @param code string Python source code to execute.
/// @param opts table Required fields:
///   `timeout` (integer) - execution time limit in seconds.
///   `max_memory_mb` (integer) - memory limit in megabytes. Not read with
///     a `session`, which has its own.
///   `on_output` (function) - called with each stdout line (string) as it is
///     produced. Must not yield.
/// Optional fields:
///   `session` (maki.interpreter.Session?) - run in this sandbox instead of
///     a fresh one, so {code} sees the globals earlier runs left and leaves
///     its own. A run that raises keeps what it had assigned by then. A
///     session takes one run at a time, and a second one waits for its turn.
///     So a tool the script calls must not run code in the same session.
///   `preamble` (string?) - Python source (imports, helpers) compiled ahead of
///     {code}. Tracebacks are rebased so line 1 is {code} line 1. Not read
///     with a `session`, which has its own.
///   `tools` (table?) - map of `name -> function` for tools the sandbox may call.
///     Each function receives the tool input table and must return `(string)` or
///     `(nil, err)`. Tool calls are batched and dispatched concurrently.
///   `files` (table?) - callbacks that serve `open()`, `os` and `pathlib`.
///     Without it, any OS call ends the run. A missing callback refuses that
///     access, and `(nil, err)` refuses one call. Binary I/O, removing and
///     renaming always raise `RuntimeError`. `os.getenv` sees only non-secret
///     variables like `HOME`. Sleeps and metadata queries, `inspect` included,
///     share a budget of `timeout` seconds, and going over ends the run.
///     - `read(path)` returns `(content)`. A refusal raises `OSError`.
///     - `write(path, content, append)` returns `(string)` or `(true)`. Writes
///       are buffered per file, and flushed before a read of that file, before
///       any tool call or metadata query, and at the end of the run. A
///       cancelled run drops them. A failed flush ends the run, unless a read
///       triggered it, then the read raises `OSError`.
///     - `inspect(path)` gets the absolute path of each metadata query
///       (`os.stat`, `os.walk`, `Path.glob`) and returns `(true)` to allow it.
///       A walk or glob covers everything under {path}. A refusal raises
///       `RuntimeError`. Needs the `fs_read` permission.
///     - `mkdir(path, parents)` returns `(true)` once the directory exists.
///       It only gets missing paths that passed `inspect`. A refusal raises
///       `OSError`.
/// @return (table, string?) Result table, plus an error string on failure.
/// @example
/// local result, err = maki.interpreter.run("print(2 + 2)", {
///   timeout = 30,
///   max_memory_mb = 256,
///   on_output = function(line) print("py: " .. line) end,
/// })
/// if err then error(err) end
/// if result.stdout then print(result.stdout) end
#[lua_fn(guard = Run, name = "run")]
async fn interpreter_run(
    lua: Lua,
    #[ctx] fs_read: bool,
    code: String,
    opts: Table,
) -> LuaResult<Pair<Table>> {
    let timeout = Duration::from_secs(required(&opts, INTERPRETER_RUN, "timeout")?);
    let on_output: Function = required(&opts, INTERPRETER_RUN, "on_output")?;
    let shared = match opts.opt::<AnyUserData>("session")? {
        Some(handle) => handle.borrow::<LuaSession>()?.clone(),
        None => LuaSession::new(new_session(&opts, INTERPRETER_RUN)?),
    };
    let tools_tbl: Option<Table> = opts.opt("tools")?;
    let files_tbl: Option<Table> = opts.opt("files")?;
    let file_fn = |name: &str| -> LuaResult<Option<Function>> {
        files_tbl.as_ref().map_or(Ok(None), |t| t.opt(name))
    };
    let read_fn = file_fn("read")?;
    let write_fn = file_fn("write")?;
    let inspect_fn = file_fn("inspect")?;
    let mkdir_fn = file_fn("mkdir")?;
    if inspect_fn.is_some() && !fs_read {
        return Err(denied_error(Permission::FsRead));
    }

    let mut fns: HashMap<String, Function> = HashMap::new();
    if let Some(t) = tools_tbl {
        for pair in t.pairs::<String, Function>() {
            let (name, f) = pair?;
            fns.insert(name, f);
        }
    }
    let names: Vec<String> = fns.keys().cloned().collect();

    let cancel = lua
        .app_data_ref::<TaskHandle>()
        .map(|h| lock_cell(&h).cancel.clone())
        .unwrap_or_else(CancelToken::none);

    let mut session = match shared.acquire(&cancel).await {
        Ok(session) => session,
        Err(e) => return Ok((None, Some(e))),
    };
    session.set_timeout(timeout);

    let (tx, mut rx) = unbounded_channel::<BridgeMsg>();
    let run = spawn_blocking(move || {
        let tools: HashMap<String, ToolFn> = names
            .into_iter()
            .map(|name| {
                let tx = tx.clone();
                let f: ToolFn = Box::new(
                    move |fn_name: &str, args: Vec<Value>, kwargs: Vec<(String, Value)>| {
                        let call = PendingCall {
                            call_id: 0,
                            name: fn_name.to_owned(),
                            args,
                            kwargs,
                        };
                        forward_calls(&tx, vec![call])
                            .map_err(|e| e.to_string())?
                            .pop()
                            .map(|(_, r)| r)
                            .unwrap_or_else(|| Err(BRIDGE_CLOSED.into()))
                    },
                );
                (name, f)
            })
            .collect();
        let resolver: AsyncResolver = {
            let tx = tx.clone();
            Box::new(move |pending| forward_calls(&tx, pending))
        };
        let files: FileFn = {
            let tx = tx.clone();
            Box::new(move |op| {
                let (reply_tx, reply_rx) = oneshot::channel();
                tx.send(BridgeMsg::File(op, reply_tx))
                    .map_err(|_| BRIDGE_CLOSED.to_owned())?;
                reply_rx
                    .blocking_recv()
                    .map_err(|_| BRIDGE_CLOSED.to_owned())?
            })
        };

        let mut flushed = 0usize;
        let result = session
            .run(&code, &tools, Some(&resolver), Some(&files), &mut |chunk| {
                flushed += chunk.len();
                for line in chunk.lines() {
                    let _ = tx.send(BridgeMsg::Line(line.to_owned()));
                }
            })
            .map_err(|e| e.to_string());
        if let Ok(ir) = &result {
            for line in ir.stdout[flushed..].lines() {
                let _ = tx.send(BridgeMsg::Line(line.to_owned()));
            }
        }
        result
    });

    let recv_loop = async {
        let mut lines = 0usize;
        while let Some(msg) = rx.recv().await {
            match msg {
                BridgeMsg::Line(line) => {
                    on_output.call::<()>(line)?;
                    lines += 1;
                    if lines.is_multiple_of(LINES_PER_YIELD) {
                        yield_now().await;
                    }
                }
                BridgeMsg::Calls(batch, reply) => {
                    let futs = batch.into_iter().map(|pc| {
                        let f = fns.get(&pc.name).cloned();
                        let lua = lua.clone();
                        // Name the tool on every failure: neither a traceback nor a
                        // list of gathered results says which call broke.
                        async move {
                            let result = call_lua_tool(lua, f, &pc).await;
                            (pc.call_id, result.map_err(|e| format!("{}: {e}", pc.name)))
                        }
                    });
                    let _ = reply.send(join_all(futs).await);
                }
                BridgeMsg::File(op, reply) => {
                    let result = match op {
                        FileOp::Read(path) => call_lua_file_fn(read_fn.as_ref(), path)
                            .await
                            .and_then(lua_tool_result),
                        FileOp::Write(w) => {
                            call_lua_file_fn(write_fn.as_ref(), (w.path, w.content, w.append))
                                .await
                                .and_then(file_ack)
                        }
                        FileOp::Inspect(path) => call_lua_file_fn(inspect_fn.as_ref(), path)
                            .await
                            .and_then(file_ack),
                        FileOp::Mkdir(dir) => {
                            call_lua_file_fn(mkdir_fn.as_ref(), (dir.path, dir.parents))
                                .await
                                .and_then(file_ack)
                        }
                    };
                    let _ = reply.send(result);
                }
            }
        }
        Ok::<(), mlua::Error>(())
    };

    // A cancel comes back as a pair error, not a raise, so the caller can
    // still report the lines it streamed before the cut.
    let (result, cb) = match cancel.race(async { tokio::join!(run, recv_loop) }).await {
        Ok(v) => v,
        Err(e) => return Ok((None, Some(e))),
    };
    cb?;
    let result = result.map_err(mlua::Error::external)?;

    let tbl = lua.create_table()?;
    match result {
        Ok(ir) => {
            if !ir.stdout.is_empty() {
                tbl.set("stdout", ir.stdout.trim_end())?;
            }
            if let Some(val) = ir.output {
                tbl.set("output", val.to_string())?;
            }
            Ok((Some(tbl), None))
        }
        Err(e) => Ok((Some(tbl), Some(e))),
    }
}

fn new_session(opts: &Table, caller: &str) -> LuaResult<Session> {
    let max_memory_mb: usize = required(opts, caller, "max_memory_mb")?;
    let preamble: String = opts.opt::<String>("preamble")?.unwrap_or_default();
    Ok(Session::new(
        &preamble,
        runner::untimed_limits(max_memory_mb * BYTES_PER_MB),
    ))
}

/// Create a Python sandbox that keeps its globals between runs: the
/// variables, functions and imports of one `maki.interpreter.run()` are there
/// for the next one that gets the same session.
///
/// What the globals hold counts toward {opts}.max_memory_mb in every later
/// run. Python frees a value once no name refers to it (monty has no `del`,
/// so assign `None`). A run that goes over the limit raises `MemoryError`
/// and empties the session, since monty cannot free what the run was
/// building.
///
/// @param opts table `max_memory_mb` (integer) - memory limit in megabytes,
///   shared by every run and what they keep. `preamble` (string?) - Python
///   source compiled ahead of the code of each run.
/// @return maki.interpreter.Session
/// @example
/// local session = maki.interpreter.session({ max_memory_mb = 64 })
/// local opts = { session = session, timeout = 10, on_output = print }
/// maki.interpreter.run("rows = [1, 2, 3]", opts)
/// maki.interpreter.run("print(sum(rows))", opts) -- 6
#[lua_fn(guard = Run, name = "session")]
fn interpreter_session(lua: &Lua, opts: Table) -> LuaResult<AnyUserData> {
    let session = new_session(&opts, INTERPRETER_SESSION)?;
    lua.create_userdata(LuaSession::new(session))
}

lua_table! {
    /// Run Python code in a memory-safe, time-limited sandbox.
    ///
    /// The sandbox uses the monty interpreter. Python code can call back into
    /// Lua-defined tools, and stdout is streamed line by line.
    ///
    /// ```lua
    /// local r, err = maki.interpreter.run("print('hello')", {
    ///   timeout = 10,
    ///   max_memory_mb = 128,
    ///   on_output = function(line) print(line) end,
    /// })
    /// ```
    "maki.interpreter" => pub(crate) fn create_interpreter_table(
        perms: &PluginPermissions,
        fs_read: bool,
    ), DOCS [
        interpreter_run(perms, fs_read),
        interpreter_session(perms),
    ]
}
