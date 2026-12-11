//! The `agent.compact` chain. Plugins write the compaction, and maki's own
//! summarizer sits at the bottom as the default each layer may call once.
//!
//! The transcript messages a layer sees are frozen tables, built once per
//! run. When one comes back we know it by identity, so the host reads
//! coverage and the fork's cached prefix as plain indices and nothing gets
//! lost on the way through Lua. Answers go the other way: both sides are read
//! by the same conversion and compared by value, so a layer is free to edit
//! what `prev` returned.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use maki_agent::agent::{
    AgentSlot, CompactAnswer, CompactJob, CompactResult, Given, Served, SummaryInputs, SummaryMode,
    resolve_given,
};
use maki_agent::cancel::CancelToken;
use maki_agent::tools::registry::BoxFuture;
use maki_providers::{Message, estimate_message_tokens};
use mlua::{
    Function, Lua, LuaSerdeExt, MultiValue, RegistryKey, Result as LuaResult, Table, Value,
};
use serde_json::Value as JsonValue;
use tokio::sync::OnceCell;
use tokio::task::spawn_blocking;

use crate::api::session::{MESSAGES_KEY, given_messages, message_table, messages_table};
use crate::api::slot::{ChainPolicy, SlotLayer, layer_plugins, run_host_chain_with};
use crate::api::util::convert::{TableExt, UNKNOWN_FIELD_ERR, json_to_lua};
use crate::runtime::strip_traceback;

const REASON_KEY: &str = "reason";
const MODEL_KEY: &str = "model";
const USABLE_KEY: &str = "usable";
const WINDOW_KEY: &str = "window";
const CARRIED_KEY: &str = "carried";
const BUDGET_KEY: &str = "budget";
const PREVIOUS_KEY: &str = "previous";
const ESTIMATE_KEY: &str = "estimate";
const SUMMARY_KEY: &str = "summary";
const RESUME_KEY: &str = "resume";
const SYSTEM_KEY: &str = "system";
const PROMPT_KEY: &str = "prompt";
const INSTRUCTIONS_KEY: &str = "instructions";
const INPUT_KEY: &str = "input";
const MODE_KEY: &str = "mode";
const TEXT_FIELDS: [&str; 3] = [SYSTEM_KEY, PROMPT_KEY, INSTRUCTIONS_KEY];
const FACT_KEYS: [&str; 9] = [
    REASON_KEY,
    MODEL_KEY,
    USABLE_KEY,
    WINDOW_KEY,
    CARRIED_KEY,
    BUDGET_KEY,
    PREVIOUS_KEY,
    MESSAGES_KEY,
    ESTIMATE_KEY,
];

const INDEX_META: &str = "__index";
const NEWINDEX_META: &str = "__newindex";
const LOCKED_META: &str = "__metatable";
/// What `getmetatable(req)` answers, so a layer cannot reach the fields below
/// and rewrite what it read or which depth it is.
const REQ_TYPE: &str = "compact req";
/// A req keeps its state in its metatable. Next to the writable values and
/// the facts, it notes what the layer read, since that is how we learn which
/// instruction lines the layer placed in its prompt.
const STORE: &str = "store";
const FACTS: &str = "facts";
const DEPTH: &str = "depth";
const READ_LINES: &str = "read_lines";
/// `READ_LINES` as of the last write of `prompt`, since a line read after it
/// cannot be in that prompt.
const PLACED_LINES: &str = "placed_lines";
const READ_PROMPT: &str = "read_prompt";
const WROTE_PROMPT: &str = "wrote_prompt";
/// The run's memo: `transcript[i]` frozen at `LIST[i + 1]`, and `ORIGIN` maps
/// each of those tables back to `i`.
const LIST: &str = "list";
const ORIGIN: &str = "origin";

const ESTIMATE_ERR: &str = "expected a string or a list of messages";
const AGENT_GONE_ERR: &str = "the agent stopped waiting for the summary";
const COMPACTION_OVER_ERR: &str = "the compaction is over";
const FOREIGN_REQ_ERR: &str = "prev takes the req this layer was given";
const READ_ONLY_ERR: &str = "is read-only";
const STRING_ERR: &str = "expected a string or nil";
const LIST_ERR: &str = "expected a list of messages or nil";

/// One firing of `agent.compact`. {ctx} is the table every layer gets.
pub(crate) struct CompactRun {
    pub job: CompactJob,
    pub cancel: CancelToken,
    pub ctx: JsonValue,
}

/// Answers with what the chain stands on when it ends: the last accepted
/// layer answer, or maki's own summary passed up (`plugin: None`). `None`
/// when the chain failed, which leaves the compaction to the agent. The
/// caller closes {state} afterwards, because a cancel drops this future
/// midway and no `Drop` may touch the VM.
pub(crate) async fn run_compact(
    lua: &Lua,
    allow_layer: &dyn Fn(&SlotLayer, &str) -> bool,
    state: &Arc<CompactState>,
) -> Option<CompactAnswer> {
    let slot = AgentSlot::Compact.name();
    let chain = async {
        state.open(lua)?;
        let default = summary_default(lua, Arc::clone(state))?;
        let policy: Arc<dyn ChainPolicy> = state.clone();
        run_host_chain_with(
            lua,
            &[slot],
            default,
            MultiValue::new(),
            allow_layer,
            Some(policy),
        )
        .await
    }
    .await;
    match chain {
        Ok(answered) => answered.and_then(|_| lock(&state.standing).take().map(|s| s.answer)),
        Err(e) => {
            tracing::warn!(
                slot,
                plugins = %layer_plugins(lua, slot),
                error = %strip_traceback(&e),
                "agent.compact chain failed"
            );
            None
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What one firing keeps on the Rust side. Holds no Lua value, so it may
/// drop anywhere, a collector sweep included.
pub(crate) struct CompactState {
    job: CompactJob,
    ctx: JsonValue,
    /// The run's table (facts, req metamethods, memo). `None` once the
    /// chain is over, so a stashed `req` reads nothing more.
    tables: Mutex<Option<RegistryKey>>,
    /// By depth, what was passed down to that layer, already validated. A
    /// layer nobody passed anything to got what the nearest one outside did.
    passed: Mutex<Vec<Option<SummaryInputs>>>,
    /// The answer the chain stands on now, which is what the `prev` of the
    /// layer being weighed returned.
    standing: Mutex<Option<Standing>>,
}

/// An answer with the list it was read from, so the next layer's answer is
/// compared to it by value, both read by the same conversion.
struct Standing {
    given: Vec<Given>,
    answer: CompactAnswer,
}

impl CompactState {
    pub(crate) fn new(job: CompactJob, ctx: JsonValue) -> Arc<Self> {
        Arc::new(Self {
            job,
            ctx,
            tables: Mutex::default(),
            passed: Mutex::default(),
            standing: Mutex::default(),
        })
    }

    pub(crate) fn open(self: &Arc<Self>, lua: &Lua) -> LuaResult<()> {
        let tables = lua.create_table()?;
        tables.raw_set(FACTS, facts_table(lua, self)?)?;
        tables.raw_set(INDEX_META, lua.create_function(req_index)?)?;
        tables.raw_set(NEWINDEX_META, lua.create_function(req_newindex)?)?;
        *lock(&self.tables) = Some(lua.create_registry_value(tables)?);
        Ok(())
    }

    pub(crate) fn close(&self, lua: &Lua) {
        let key = lock(&self.tables).take();
        if let Some(key) = key {
            let _ = lua.remove_registry_value(key);
        }
    }

    fn tables(&self, lua: &Lua) -> LuaResult<Table> {
        let tables = lock(&self.tables);
        let key = tables
            .as_ref()
            .ok_or_else(|| mlua::Error::runtime(COMPACTION_OVER_ERR))?;
        lua.registry_value(key)
    }

    /// The frozen tables of `transcript[..summarized]`, built on first use.
    async fn memo(&self, lua: &Lua) -> LuaResult<Table> {
        let tables = self.tables(lua)?;
        if let Some(list) = tables.opt::<Table>(LIST)? {
            return Ok(list);
        }
        let list = messages_table(lua, &self.job.transcript[..self.job.summarized]).await?;
        // Another layer may have built it while we yielded. Two memos would
        // give the same message two identities.
        if let Some(built) = tables.opt::<Table>(LIST)? {
            return Ok(built);
        }
        let origin = lua.create_table()?;
        for (index, message) in list.sequence_values::<Table>().enumerate() {
            let message = message?;
            freeze(&message)?;
            origin.raw_set(message, index)?;
        }
        tables.raw_set(LIST, &list)?;
        tables.raw_set(ORIGIN, origin)?;
        Ok(list)
    }

    /// A fresh plain list of the first {len} memo tables.
    async fn head(&self, lua: &Lua, len: usize) -> LuaResult<Table> {
        let memo = self.memo(lua).await?;
        let head = lua.create_table_with_capacity(len, 0)?;
        for index in 1..=len {
            head.raw_set(index, memo.raw_get::<Value>(index)?)?;
        }
        head.set_metatable(Some(lua.array_metatable()))?;
        Ok(head)
    }

    /// {messages} as given entries, a table of the memo by its index. Before
    /// the memo exists no table can be an original.
    async fn read_given(
        &self,
        lua: &Lua,
        messages: &Table,
    ) -> LuaResult<Result<Vec<Given>, String>> {
        let origin: Option<Table> = self.tables(lua)?.raw_get(ORIGIN)?;
        given_messages(lua, messages, origin.as_ref()).await
    }

    /// {given} resolved against the transcript and checked as a whole, off
    /// the Lua thread.
    async fn resolved(&self, given: Vec<Given>) -> LuaResult<Result<Vec<Message>, String>> {
        let transcript = Arc::clone(&self.job.transcript);
        spawn_blocking(move || resolve_given(&transcript, given).map_err(|e| e.to_string()))
            .await
            .map_err(mlua::Error::external)
    }

    /// What was passed down to the layer at {depth}, the default at 0.
    fn passed_to(&self, depth: usize) -> SummaryInputs {
        let passed = lock(&self.passed);
        let nearest = passed.iter().skip(depth).flatten().next();
        nearest.cloned().unwrap_or_else(|| SummaryInputs {
            instructions: self.job.instructions.clone(),
            ..SummaryInputs::default()
        })
    }

    fn record_passed(&self, depth: usize, inputs: SummaryInputs) {
        let mut passed = lock(&self.passed);
        if passed.len() <= depth {
            passed.resize(depth + 1, None);
        }
        passed[depth] = Some(inputs);
    }

    async fn input_table(&self, lua: &Lua, input: &[Given]) -> LuaResult<Table> {
        let list = lua.create_table_with_capacity(input.len(), 0)?;
        let memo = OnceCell::new();
        for (index, given) in input.iter().enumerate() {
            let message = match given {
                Given::Transcript(i) => memo
                    .get_or_try_init(|| self.memo(lua))
                    .await?
                    .raw_get(i + 1)?,
                Given::New(message) => message_table(lua, message)?,
            };
            list.raw_set(index + 1, message)?;
        }
        list.set_metatable(Some(lua.array_metatable()))?;
        Ok(list)
    }

    /// The five writable fields of the req at {depth}, as passed to its `prev`.
    async fn read_req(
        &self,
        lua: &Lua,
        depth: usize,
        args: &MultiValue,
    ) -> Result<SummaryInputs, String> {
        let meta = match args.front() {
            Some(Value::Table(req)) => req.metatable(),
            _ => None,
        };
        let meta = meta
            .filter(|meta| meta.opt::<usize>(DEPTH).ok().flatten() == Some(depth))
            .ok_or(FOREIGN_REQ_ERR)?;
        let read = async {
            let store: Table = meta.raw_get(STORE)?;
            let text = |key: &str| store.opt::<String>(key).map(non_blank);
            let prompt = text(PROMPT_KEY)?;
            // A layer that wrote the prompt placed the lines it read by then.
            // If it read the old prompt first, its prompt may build on that one, so
            // it keeps what the old one placed too.
            let inherited = self.passed_to(depth).placed_instructions;
            let placed = if meta.opt_bool(WROTE_PROMPT).unwrap_or_default() {
                let built_on = meta.opt_bool(READ_PROMPT).unwrap_or_default();
                let read = meta.opt::<String>(PLACED_LINES)?;
                add_lines(inherited.filter(|_| built_on), read.as_deref())
            } else {
                inherited
            };
            let input = match store.opt::<Table>(INPUT_KEY)? {
                Some(input) => Some(self.read_input(lua, &input).await?),
                None => None,
            };
            let mode = store.opt::<String>(MODE_KEY)?;
            Ok::<_, mlua::Error>(SummaryInputs {
                system: text(SYSTEM_KEY)?,
                instructions: text(INSTRUCTIONS_KEY)?,
                input,
                mode: mode
                    .as_deref()
                    .and_then(SummaryMode::parse)
                    .unwrap_or_default(),
                placed_instructions: placed.filter(|_| prompt.is_some()),
                prompt,
            })
        };
        read.await.map_err(|e| strip_traceback(&e))
    }

    /// `input` as given entries, refused here when the summary could not
    /// read it, so the layer that wrote it sees the error.
    async fn read_input(&self, lua: &Lua, input: &Table) -> LuaResult<Vec<Given>> {
        let located = |e| mlua::Error::runtime(format!("{INPUT_KEY}: {e}"));
        let given = self.read_given(lua, input).await?.map_err(located)?;
        self.resolved(given.clone()).await?.map_err(located)?;
        Ok(given)
    }

    /// Whether {answer} stands. A list equal to the standing one keeps its
    /// author and was admitted already, and a new summary moves the credit.
    /// Any other list is checked and admitted, and its layer wrote it.
    async fn weigh(&self, lua: &Lua, plugin: &Arc<str>, answer: &MultiValue) -> Result<(), String> {
        let answer = match answer.front() {
            Some(Value::Table(answer)) => answer,
            other => {
                let got = other.map_or("nothing", Value::type_name);
                return Err(format!(
                    "must return a table with `{MESSAGES_KEY}`, got {got}"
                ));
            }
        };
        let field = |e: mlua::Error| e.to_string();
        let messages = match answer.get::<Value>(MESSAGES_KEY).map_err(field)? {
            Value::Table(messages) => messages,
            other => {
                return Err(format!(
                    "`{MESSAGES_KEY}` must be a list of messages, got {}",
                    other.type_name()
                ));
            }
        };
        let summary = answer
            .opt::<String>(SUMMARY_KEY)
            .map_err(|e| format!("`{SUMMARY_KEY}`: {e}"))?
            .unwrap_or_default();
        let resume = answer
            .opt::<String>(RESUME_KEY)
            .map_err(|e| format!("`{RESUME_KEY}`: {e}"))?;
        let resume = non_blank(resume);
        let located = |e| format!("`{MESSAGES_KEY}`: {e}");
        let given = self
            .read_given(lua, &messages)
            .await
            .map_err(field)?
            .map_err(located)?;
        if let Some(standing) = lock(&self.standing).as_mut().filter(|s| s.given == given) {
            let result = &mut standing.answer.result;
            if result.summary != summary {
                result.summary = summary;
                standing.answer.plugin = Some(Arc::clone(plugin));
            }
            result.resume = resume;
            return Ok(());
        }
        let result = CompactResult {
            messages: self
                .resolved(given.clone())
                .await
                .map_err(field)?
                .map_err(located)?,
            summary,
            resume,
        };
        self.job.admit(&result)?;
        *lock(&self.standing) = Some(Standing {
            given,
            answer: CompactAnswer {
                result,
                plugin: Some(Arc::clone(plugin)),
                author: Some(Arc::clone(plugin)),
            },
        });
        Ok(())
    }

    /// The table the default answers with. The served answer becomes the
    /// standing one, maki's own, read back from that table so a layer that
    /// passes it on compares equal.
    async fn served_table(&self, lua: &Lua, served: Served) -> LuaResult<Table> {
        let messages = messages_table(lua, &served.result.messages).await?;
        let given = self
            .read_given(lua, &messages)
            .await?
            .map_err(mlua::Error::runtime)?;
        let table = lua.create_table()?;
        table.set(MESSAGES_KEY, messages)?;
        table.set(SUMMARY_KEY, served.result.summary.as_str())?;
        table.set(RESUME_KEY, served.result.resume.as_deref())?;
        table.set(MODE_KEY, served.mode.as_str())?;
        *lock(&self.standing) = Some(Standing {
            given,
            answer: CompactAnswer {
                result: served.result,
                plugin: None,
                author: None,
            },
        });
        Ok(table)
    }
}

impl ChainPolicy for CompactState {
    /// A fresh req over what was passed down to {depth}, read from the run
    /// rather than from the arguments, and a fresh `ctx`. Edits a skipped
    /// layer made to its own req never reach an inner one.
    fn args_for<'a>(
        &'a self,
        lua: &'a Lua,
        depth: usize,
        plugin: &'a Arc<str>,
        _: MultiValue,
    ) -> BoxFuture<'a, LuaResult<MultiValue>> {
        Box::pin(async move {
            let tables = self.tables(lua)?;
            let given = self.passed_to(depth);
            let store = lua.create_table()?;
            store.raw_set(SYSTEM_KEY, given.system)?;
            store.raw_set(PROMPT_KEY, given.prompt)?;
            store.raw_set(INSTRUCTIONS_KEY, given.instructions)?;
            store.raw_set(MODE_KEY, given.mode.as_str())?;
            if let Some(input) = &given.input {
                store.raw_set(INPUT_KEY, self.input_table(lua, input).await?)?;
            }
            let meta = lua.create_table()?;
            meta.raw_set(INDEX_META, tables.raw_get::<Function>(INDEX_META)?)?;
            meta.raw_set(NEWINDEX_META, tables.raw_get::<Function>(NEWINDEX_META)?)?;
            meta.raw_set(LOCKED_META, REQ_TYPE)?;
            meta.raw_set(STORE, store)?;
            meta.raw_set(FACTS, tables.raw_get::<Table>(FACTS)?)?;
            meta.raw_set(DEPTH, depth)?;
            if let Some(previous) = &self.job.previous
                && previous.plugin.as_deref() == Some(plugin.as_ref())
            {
                meta.raw_set(PREVIOUS_KEY, self.head(lua, previous.len).await?)?;
            }
            let req = lua.create_table()?;
            req.set_metatable(Some(meta))?;
            Ok(MultiValue::from_vec(vec![
                Value::Table(req),
                json_to_lua(lua, &self.ctx)?,
            ]))
        })
    }

    fn pass_down<'a>(
        &'a self,
        lua: &'a Lua,
        depth: usize,
        args: &'a MultiValue,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let inputs = self.read_req(lua, depth, args).await?;
            self.job.link.note_asked(&inputs);
            self.record_passed(depth - 1, inputs);
            Ok(())
        })
    }

    fn accept<'a>(
        &'a self,
        lua: &'a Lua,
        depth: usize,
        plugin: &'a Arc<str>,
        answer: &'a MultiValue,
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let Err(error) = self.weigh(lua, plugin, answer).await else {
                return true;
            };
            tracing::warn!(
                slot = AgentSlot::Compact.name(),
                %plugin,
                depth,
                %error,
                "agent.compact layer answer refused, falling back"
            );
            false
        })
    }

    /// A layer that turned a whole request into a partial one owns the rest.
    /// If it fails, what its `prev` returned read only part of the turns, so
    /// no layer outside may keep it and the host summarizes the whole part.
    /// The voided answer stops standing too, or an outer answer equal to it
    /// would slip through as already admitted.
    fn inherits(&self, depth: usize) -> bool {
        let summarized = self.job.summarized;
        let inherits = self.passed_to(depth - 1).covers_whole(summarized)
            || !self.passed_to(depth).covers_whole(summarized);
        if !inherits {
            lock(&self.standing).take();
        }
        inherits
    }
}

/// A req's metatable, which only the host reaches.
fn req_meta(req: &Table) -> LuaResult<Table> {
    req.metatable()
        .ok_or_else(|| mlua::Error::runtime(FOREIGN_REQ_ERR))
}

/// Writable fields first, then `previous`, then the run's facts. Reads of
/// `instructions` and `prompt` are noted, which is how `read_req` learns what
/// the layer placed in its prompt.
fn req_index(_: &Lua, (req, key): (Table, Value)) -> LuaResult<Value> {
    let Value::String(key) = key else {
        return Ok(Value::Nil);
    };
    let meta = req_meta(&req)?;
    let key = key.to_str()?;
    let key: &str = &key;
    if is_writable(key) {
        let value: Value = meta.raw_get::<Table>(STORE)?.raw_get(key)?;
        match (key, &value) {
            (INSTRUCTIONS_KEY, Value::String(read)) => {
                let read = read.to_str()?;
                let lines = add_lines(meta.opt(READ_LINES)?, Some(&*read));
                meta.raw_set(READ_LINES, lines)?;
            }
            (PROMPT_KEY, _) if meta.opt_bool(WROTE_PROMPT).is_none() => {
                meta.raw_set(READ_PROMPT, true)?;
            }
            _ => {}
        }
        return Ok(value);
    }
    if key == PREVIOUS_KEY {
        return meta.raw_get(PREVIOUS_KEY);
    }
    meta.raw_get::<Table>(FACTS)?.raw_get(key)
}

/// Only the five writable fields take a value, each checked here, so a bad
/// one throws on the line that wrote it rather than at `prev`.
fn req_newindex(lua: &Lua, (req, key, value): (Table, String, Value)) -> LuaResult<()> {
    let meta = req_meta(&req)?;
    let value = match (key.as_str(), value) {
        (_, value) if !value.is_nil() && !value.is_null() => value,
        (MODE_KEY, _) => Value::String(lua.create_string(SummaryMode::default().as_str())?),
        _ => Value::Nil,
    };
    let wrong = |expected: &str| {
        mlua::Error::runtime(format!("req.{key}: {expected}, got {}", value.type_name()))
    };
    match (key.as_str(), &value) {
        (SYSTEM_KEY | PROMPT_KEY | INSTRUCTIONS_KEY, Value::Nil | Value::String(_)) => {}
        (SYSTEM_KEY | PROMPT_KEY | INSTRUCTIONS_KEY, _) => return Err(wrong(STRING_ERR)),
        (INPUT_KEY, Value::Nil | Value::Table(_)) => {}
        (INPUT_KEY, _) => return Err(wrong(LIST_ERR)),
        (MODE_KEY, Value::String(mode))
            if mode
                .to_str()
                .is_ok_and(|mode| SummaryMode::parse(&mode).is_some()) => {}
        (MODE_KEY, Value::String(mode)) => return Err(unknown_mode(&mode.to_string_lossy())),
        (MODE_KEY, _) => return Err(unknown_mode(value.type_name())),
        (fact, _) if FACT_KEYS.contains(&fact) => {
            return Err(mlua::Error::runtime(format!("req.{key} {READ_ONLY_ERR}")));
        }
        _ => {
            return Err(mlua::Error::runtime(format!(
                "req.{key}: {UNKNOWN_FIELD_ERR}"
            )));
        }
    }
    if key == PROMPT_KEY {
        meta.raw_set(WROTE_PROMPT, true)?;
        meta.raw_set(PLACED_LINES, meta.raw_get::<Value>(READ_LINES)?)?;
    }
    meta.raw_get::<Table>(STORE)?.raw_set(key, value)
}

fn is_writable(key: &str) -> bool {
    TEXT_FIELDS.contains(&key) || key == INPUT_KEY || key == MODE_KEY
}

/// The facts every req of the run reads. The functions hold the run weakly,
/// so a stashed req pins nothing once the chain is gone.
fn facts_table(lua: &Lua, state: &Arc<CompactState>) -> LuaResult<Table> {
    let job = &state.job;
    let facts = lua.create_table()?;
    facts.raw_set(REASON_KEY, job.reason.as_str())?;
    facts.raw_set(MODEL_KEY, job.model.as_str())?;
    facts.raw_set(USABLE_KEY, job.usable)?;
    facts.raw_set(WINDOW_KEY, job.window)?;
    facts.raw_set(CARRIED_KEY, job.carried())?;
    facts.raw_set(BUDGET_KEY, job.budget)?;
    let weak = Arc::downgrade(state);
    facts.raw_set(
        MESSAGES_KEY,
        lua.create_async_function(move |lua, _: MultiValue| {
            let state = weak.upgrade();
            async move {
                let state = alive(state)?;
                state.head(&lua, state.job.summarized).await
            }
        })?,
    )?;
    let weak = Arc::downgrade(state);
    facts.raw_set(
        ESTIMATE_KEY,
        lua.create_async_function(move |lua, (_req, subject): (Value, Value)| {
            estimate(lua, weak.upgrade(), subject)
        })?,
    )?;
    Ok(facts)
}

fn alive(state: Option<Arc<CompactState>>) -> LuaResult<Arc<CompactState>> {
    state.ok_or_else(|| mlua::Error::runtime(COMPACTION_OVER_ERR))
}

/// A list counts what the summary would read, originals included verbatim.
async fn estimate(lua: Lua, state: Option<Arc<CompactState>>, subject: Value) -> LuaResult<u32> {
    let state = alive(state)?;
    let messages = match subject {
        Value::String(text) => vec![Message::user(text.to_str()?.to_owned())],
        Value::Table(messages) => {
            let located = |e| mlua::Error::runtime(format!("{ESTIMATE_KEY}: {e}"));
            let given = state.read_given(&lua, &messages).await?.map_err(located)?;
            state.resolved(given).await?.map_err(located)?
        }
        other => {
            return Err(mlua::Error::runtime(format!(
                "{ESTIMATE_KEY}: {ESTIMATE_ERR}, got {}",
                other.type_name()
            )));
        }
    };
    Ok(estimate_message_tokens(&messages))
}

/// The bottom of the chain: asks the agent for the summary through the run's
/// link with what was passed down to it, read from the run rather than from
/// its arguments, which every layer already had checked at its `prev`.
fn summary_default(lua: &Lua, state: Arc<CompactState>) -> LuaResult<Function> {
    lua.create_async_function(move |lua, _: MultiValue| {
        let state = Arc::clone(&state);
        async move {
            let served = state
                .job
                .link
                .open(state.passed_to(0))
                .ok_or_else(|| mlua::Error::runtime(AGENT_GONE_ERR))?
                .await
                .map_err(|_| mlua::Error::runtime(AGENT_GONE_ERR))?
                .map_err(mlua::Error::runtime)?;
            state.served_table(&lua, served).await
        }
    })
}

/// Makes {table} and every table in it read-only, so an in-place edit throws.
/// A copy from `maki.deepcopy` is editable again.
fn freeze(table: &Table) -> LuaResult<()> {
    if table.is_readonly() {
        return Ok(());
    }
    table.set_readonly(true);
    for pair in table.pairs::<Value, Value>() {
        if let (_, Value::Table(inner)) = pair? {
            freeze(&inner)?;
        }
    }
    Ok(())
}

fn unknown_mode(got: &str) -> mlua::Error {
    let [summary, fork] = [SummaryMode::Summary, SummaryMode::Fork].map(SummaryMode::as_str);
    mlua::Error::runtime(format!(
        r#"req.{MODE_KEY}: expected "{summary}" or "{fork}", got "{got}""#
    ))
}

/// {placed} with each non-blank line of {text} it lacks, one per line.
fn add_lines(placed: Option<String>, text: Option<&str>) -> Option<String> {
    let mut placed = placed.unwrap_or_default();
    for line in text.into_iter().flat_map(str::lines).map(str::trim) {
        if line.is_empty() || placed.lines().any(|known| known == line) {
            continue;
        }
        if !placed.is_empty() {
            placed.push('\n');
        }
        placed.push_str(line);
    }
    (!placed.is_empty()).then_some(placed)
}

fn non_blank(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.trim().is_empty())
}
