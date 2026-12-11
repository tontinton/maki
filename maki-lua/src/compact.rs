//! The `agent.compact` chain: plugins write the compaction, the agent's own
//! summarizer sits at the bottom as the default every layer may call once.

use std::sync::{Arc, Mutex, Weak};

use maki_agent::agent::{
    AgentSlot, CompactAnswer, CompactJob, CompactResult, SummaryDoor, SummaryInputs,
};
use maki_agent::cancel::CancelToken;
use maki_providers::Message;
use mlua::{Function, Lua, MultiValue, Result as LuaResult, Table, Value};
use serde_json::Value as JsonValue;

use crate::api::session::{MESSAGES_KEY, checked_messages, messages_table};
use crate::api::slot::{ChainCheck, SlotLayer, chain_check, layer_plugins, run_host_chain_with};
use crate::api::util::convert::{TableExt, json_to_lua};
use crate::runtime::strip_traceback;

const REASON_KEY: &str = "reason";
const MODEL_KEY: &str = "model";
const USABLE_KEY: &str = "usable";
const WINDOW_KEY: &str = "window";
const CARRIED_KEY: &str = "carried";
const PREVIOUS_KEY: &str = "previous";
const SUMMARY_KEY: &str = "summary";
const RESUME_KEY: &str = "resume";
const INSTRUCTIONS_KEY: &str = "instructions";
const SYSTEM_KEY: &str = "system";
const PROMPT_KEY: &str = "prompt";
const INPUT_KEY: &str = "input";
const AGENT_GONE_ERR: &str = "the agent stopped waiting for the summary";
const COMPACTION_OVER_ERR: &str = "the compaction is over";

/// One firing of `agent.compact`. {call} is the `ctx` table a layer gets.
pub(crate) struct CompactRun {
    pub req: CompactJob,
    pub cancel: CancelToken,
    pub call: JsonValue,
}

/// Answers with the last layer answer that passed [`answer_check`]. The
/// default's own answer never counts, because the agent already holds it, so
/// `None` leaves the compaction to the agent.
pub(crate) async fn run_compact(
    lua: &Lua,
    allow_layer: &dyn Fn(&SlotLayer, &str) -> bool,
    req: CompactJob,
    call: JsonValue,
) -> Option<CompactAnswer> {
    let slot = AgentSlot::Compact.name();
    let accepted: Arc<Mutex<Option<CompactAnswer>>> = Arc::default();
    let chain = async {
        let req_table = request_table(lua, &req).await?;
        let args = MultiValue::from_vec(vec![Value::Table(req_table), json_to_lua(lua, &call)?]);
        let default = summary_default(lua, req.door)?;
        let check = answer_check(Arc::clone(&accepted));
        run_host_chain_with(lua, &[slot], default, args, allow_layer, Some(check)).await
    };
    if let Err(e) = chain.await {
        tracing::warn!(
            slot,
            plugins = %layer_plugins(lua, slot),
            error = %strip_traceback(&e),
            "agent.compact chain failed"
        );
    }
    accepted.lock().expect("compact answer").take()
}

/// Keeps every answer that reads as a [`CompactResult`] and rejects the rest,
/// which the chain then treats as a throw at that layer. The chain unwinds
/// innermost first, so a layer passing an answer up unchanged leaves the
/// credit with the layer that built it.
fn answer_check(accepted: Arc<Mutex<Option<CompactAnswer>>>) -> ChainCheck {
    chain_check(move |lua, plugin, values| {
        let accepted = Arc::clone(&accepted);
        Box::pin(async move {
            let result = match result_from_lua(lua, values).await {
                Ok(result) => result,
                Err(error) => {
                    tracing::warn!(
                        slot = AgentSlot::Compact.name(),
                        %plugin,
                        %error,
                        "agent.compact layer answered off contract, skipped"
                    );
                    return false;
                }
            };
            let mut accepted = accepted.lock().expect("compact answer");
            if accepted.as_ref().is_none_or(|seen| seen.result != result) {
                *accepted = Some(CompactAnswer {
                    result,
                    plugin: Arc::clone(plugin),
                });
            }
            true
        })
    })
}

fn head(transcript: &[Message], len: usize) -> &[Message] {
    &transcript[..len.min(transcript.len())]
}

async fn request_table(lua: &Lua, req: &CompactJob) -> LuaResult<Table> {
    let table = lua.create_table()?;
    table.set(REASON_KEY, req.reason.as_str())?;
    table.set(INSTRUCTIONS_KEY, req.instructions.as_deref())?;
    table.set(MODEL_KEY, req.model.as_str())?;
    table.set(USABLE_KEY, req.usable)?;
    table.set(WINDOW_KEY, req.window)?;
    table.set(CARRIED_KEY, req.carried())?;
    if req.previous > 0 {
        let previous = messages_table(lua, head(&req.transcript, req.previous)).await?;
        table.set(PREVIOUS_KEY, previous)?;
    }
    let transcript: Weak<Vec<Message>> = Arc::downgrade(&req.transcript);
    let summarized = req.summarized;
    let messages = lua.create_async_function(move |lua, _: MultiValue| {
        let transcript = transcript.upgrade();
        async move {
            let transcript = transcript.ok_or_else(|| mlua::Error::runtime(COMPACTION_OVER_ERR))?;
            messages_table(&lua, head(&transcript, summarized)).await
        }
    })?;
    table.set(MESSAGES_KEY, messages)?;
    Ok(table)
}

/// The bottom of the chain: asks the agent for the summary through {door},
/// with whatever a layer left in `system`, `prompt`, `instructions` and
/// `input`. The text fields are read before the `input` check yields, so a
/// layer editing `req` meanwhile cannot change what was asked for.
fn summary_default(lua: &Lua, door: SummaryDoor) -> LuaResult<Function> {
    let door = Arc::new(door);
    lua.create_async_function(move |lua, (req, _ctx): (Table, Value)| {
        let door = Arc::clone(&door);
        async move {
            let system = non_blank(req.opt(SYSTEM_KEY)?);
            let prompt = non_blank(req.opt(PROMPT_KEY)?);
            let instructions = non_blank(req.opt(INSTRUCTIONS_KEY)?);
            let input = match req.opt::<Table>(INPUT_KEY)? {
                Some(messages) => Some(
                    checked_messages(&lua, &messages)
                        .await?
                        .map_err(|e| mlua::Error::runtime(format!("{INPUT_KEY}: {e}")))?,
                ),
                None => None,
            };
            let inputs = SummaryInputs {
                system,
                prompt,
                instructions,
                input,
            };
            let result = door
                .open(inputs)
                .ok_or_else(|| mlua::Error::runtime(AGENT_GONE_ERR))?
                .await
                .map_err(|_| mlua::Error::runtime(AGENT_GONE_ERR))?
                .map_err(mlua::Error::runtime)?;
            result_table(&lua, result).await
        }
    })
}

fn non_blank(text: Option<String>) -> Option<String> {
    text.filter(|text| !text.trim().is_empty())
}

async fn result_table(lua: &Lua, result: CompactResult) -> LuaResult<Table> {
    let table = lua.create_table()?;
    table.set(MESSAGES_KEY, messages_table(lua, &result.messages).await?)?;
    table.set(SUMMARY_KEY, result.summary)?;
    table.set(RESUME_KEY, result.resume)?;
    Ok(table)
}

/// A layer's answer: `messages` checked like `maki.session.new`, `summary`
/// defaulting to empty, and a blank `resume` read as none.
async fn result_from_lua(lua: &Lua, values: &MultiValue) -> Result<CompactResult, String> {
    let table = match values.iter().next() {
        Some(Value::Table(table)) => table,
        other => {
            let got = other.map_or("nothing", Value::type_name);
            return Err(format!(
                "must return a table with `{MESSAGES_KEY}`, got {got}"
            ));
        }
    };
    let messages = match table
        .get::<Value>(MESSAGES_KEY)
        .map_err(|e| e.to_string())?
    {
        Value::Table(messages) => checked_messages(lua, &messages)
            .await
            .map_err(|e| e.to_string())??,
        other => {
            return Err(format!(
                "`{MESSAGES_KEY}` must be a list of messages, got {}",
                other.type_name()
            ));
        }
    };
    let summary = table
        .opt::<String>(SUMMARY_KEY)
        .map_err(|e| format!("`{SUMMARY_KEY}`: {e}"))?
        .unwrap_or_default();
    let resume = non_blank(
        table
            .opt::<String>(RESUME_KEY)
            .map_err(|e| format!("`{RESUME_KEY}`: {e}"))?,
    );
    Ok(CompactResult {
        messages,
        summary,
        resume,
    })
}
