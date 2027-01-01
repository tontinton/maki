use std::collections::HashMap;
use std::fmt::Display;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use maki_lua_macro::{lua_fn, lua_table};
use maki_providers::Message;
use maki_storage::id::MakiId;
use mlua::{Function, Lua, Result as LuaResult, Table, Value};

use crate::agent_autocmd::{MESSAGE_KEY, host_event_fields};
use crate::api::session::message_table;
use crate::api::util::convert::{TableExt, parse_string_or_seq};
use crate::api::util::dispatch::{DepthGuard, Reentry};
use crate::plugin_permissions::{Permission, grant_hint};
use crate::runtime::{Lineage, quoted_list, run_on_behalf_of, strip_traceback, warn_plugin_once};

static NEXT_AUTOCMD_ID: AtomicU64 = AtomicU64::new(1);

const WILDCARD_PATTERN: &str = "*";
const EVENT_ARG_ERR: &str = "event must be a string or string[]";
const PATTERN_ARG_ERR: &str = "pattern must be a string or string[]";

pub(crate) struct AutocmdEntry {
    pub id: u64,
    pub callback: Function,
    pub plugin: Arc<str>,
    pub once: bool,
    pub patterns: Option<Vec<String>>,
    /// Whether the plugin holds `session_read`, so it gets a host event
    /// whole rather than only its metadata.
    pub reads_content: bool,
}

#[derive(Default)]
pub(crate) struct AutocmdStore {
    pub(crate) listeners: HashMap<String, Vec<AutocmdEntry>>,
}

impl AutocmdStore {
    pub fn register(&mut self, event: String, entry: AutocmdEntry) {
        self.listeners.entry(event).or_default().push(entry);
    }

    pub fn remove(&mut self, id: u64) {
        for entries in self.listeners.values_mut() {
            entries.retain(|e| e.id != id);
        }
        self.listeners.retain(|_, v| !v.is_empty());
    }

    pub fn clear_plugin(&mut self, plugin: &str) {
        for entries in self.listeners.values_mut() {
            entries.retain(|e| e.plugin.as_ref() != plugin);
        }
        self.listeners.retain(|_, v| !v.is_empty());
    }
}

fn pattern_matches(patterns: Option<&[String]>, fired: Option<&str>) -> bool {
    match patterns {
        None => true,
        Some(ps) => {
            ps.iter().any(|p| p == WILDCARD_PATTERN)
                || fired.is_some_and(|f| ps.iter().any(|p| p == f))
        }
    }
}

/// One dispatch path for host-fired and plugin-fired events. Never throws.
/// Each callback runs in its own coroutine under its own detached task
/// scope, so it may suspend (the `maki.fs.*` helpers park on
/// `spawn_blocking`); an inline resume would die with "attempt to yield
/// across metamethod / C-call boundary". The per-callback scope also means
/// task-owned jobs a handler starts die with that handler instead of
/// outliving it to the end of the batch.
///
/// The snapshot below looks racy but is not: all Lua runs on the runtime
/// thread and plugin unloads arrive through the request channel, so nothing
/// can touch the store mid-dispatch.
///
/// `data` is shared across callbacks (nvim does the same), but each callback
/// gets its own `ev` table, so one plugin's mutation cannot leak into the
/// next. A callback whose plugin lacks `session_read` shares a second `data`
/// instead, built once before any callback runs, holding only the keys
/// [`HostEventKind::fields`](crate::agent_autocmd::HostEventKind::fields)
/// calls metadata. An event the host never fires is a plugin's own, and
/// arrives as fired.
///
/// `message` is the reply a `TurnComplete` carries, and it becomes
/// `data.message` only when a listener of this event holds `session_read`. A
/// reply nobody is waiting for is therefore never built, and leaving it out
/// still counts as a cut, so a plugin without the permission is told so.
///
/// Each callback runs on behalf of {session}, the session the event is
/// about, so an id-less `maki.session.read` in it answers for that session.
pub(crate) async fn dispatch(
    lua: Lua,
    event: String,
    pattern: Option<String>,
    data: Value,
    message: Option<Message>,
    session: Option<MakiId>,
) {
    let Ok(_guard) = DepthGuard::enter(&lua, "autocmd", &event, Reentry::Vm) else {
        tracing::warn!(event, "autocmd dispatch exceeded max depth, skipping");
        return;
    };
    let snapshot: Vec<(u64, Arc<str>, Function, bool)> = {
        let Some(mut store) = lua.app_data_mut::<AutocmdStore>() else {
            return;
        };
        let Some(entries) = store.listeners.get_mut(&event) else {
            return;
        };
        let mut snapshot = Vec::new();
        // Drop `once` entries now, at snapshot time: if a callback refires
        // the same event they are already gone, so they stay exactly-once.
        entries.retain(|e| {
            let fires = pattern_matches(e.patterns.as_deref(), pattern.as_deref());
            if fires {
                snapshot.push((
                    e.id,
                    Arc::clone(&e.plugin),
                    e.callback.clone(),
                    e.reads_content,
                ));
            }
            !(fires && e.once)
        });
        snapshot
    };
    let readers = snapshot
        .iter()
        .filter(|(.., reads_content)| *reads_content)
        .count();
    let withheld = (message.is_some() && readers == 0).then_some(MESSAGE_KEY);
    if let (Some(message), Value::Table(data)) = (message, &data)
        && readers > 0
        && let Err(e) =
            message_table(&lua, &message).and_then(|message| data.set(MESSAGE_KEY, message))
    {
        tracing::warn!(event, error = %e, "autocmd reply not attached");
    }
    let redacted = if readers == snapshot.len() {
        None
    } else {
        match metadata_only(&lua, &event, &data, withheld) {
            Ok(redacted) => redacted,
            Err(e) => {
                tracing::warn!(event, error = %e, "failed to build redacted autocmd data");
                return;
            }
        }
    };
    for (id, plugin, callback, reads_content) in snapshot {
        let data = match &redacted {
            Some((stripped, removed)) if !reads_content => {
                warn_plugin_once(&lua, &plugin, &event, || {
                    content_omitted_message(&plugin, &event, removed)
                });
                stripped
            }
            _ => &data,
        };
        let ev = match make_ev_table(&lua, id, &event, pattern.as_deref(), data) {
            Ok(ev) => ev,
            Err(e) => {
                tracing::warn!(event, error = %e, "failed to build autocmd ev table");
                return;
            }
        };
        if let Err(e) = run_on_behalf_of(&lua, session, callback.call_async::<()>(ev)).await {
            tracing::warn!(
                event,
                plugin = &*plugin,
                error = %strip_traceback(&e),
                "plugin callback failed"
            );
        }
    }
}

/// {data} cut down to the keys {event} classifies as metadata, and the keys
/// cut, sorted. `None` when nothing was cut, so the caller shares the
/// original and warns nobody, and for an event the host never fires.
///
/// An allowlist on purpose: a key the host sends but nobody classified is
/// cut too, so a field that slips past the pin test fails closed.
///
/// {withheld} is a key the caller left out because no listener holds the
/// permission for it, so it counts as cut too.
///
/// Most events carry only metadata, so the keys are checked before anything
/// is built. A key that is not a string is cut by its type name and never
/// formatted, because a plugin can fire a host event with a key whose
/// `__tostring` throws, and that must not drop the event for everyone.
fn metadata_only(
    lua: &Lua,
    event: &str,
    data: &Value,
    withheld: Option<&str>,
) -> LuaResult<Option<(Value, Vec<String>)>> {
    let (Some(fields), Value::Table(table)) = (host_event_fields(event), data) else {
        return Ok(None);
    };
    let is_metadata = |key: &Value| matches!(key, Value::String(k) if k.to_str().is_ok_and(|k| fields.is_metadata(&k)));
    if withheld.is_none()
        && table
            .pairs::<Value, Value>()
            .all(|pair| pair.is_ok_and(|(key, _)| is_metadata(&key)))
    {
        return Ok(None);
    }
    let stripped = lua.create_table()?;
    let mut removed: Vec<String> = withheld.into_iter().map(str::to_owned).collect();
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair?;
        if is_metadata(&key) {
            stripped.raw_set(key, value)?;
        } else if let Value::String(k) = &key {
            removed.push(k.to_string_lossy());
        } else {
            removed.push(format!("[{}]", key.type_name()));
        }
    }
    removed.sort_unstable();
    removed.dedup();
    stripped.set_metatable(table.metatable())?;
    Ok(Some((Value::Table(stripped), removed)))
}

pub fn content_omitted_message(plugin: &str, event: &str, removed: &[impl Display]) -> String {
    format!(
        "plugin {plugin}: '{event}' arrives without {}, which needs '{}'. {}",
        quoted_list(removed),
        Permission::SessionRead,
        grant_hint(&[Permission::SessionRead])
    )
}

fn make_ev_table(
    lua: &Lua,
    id: u64,
    event: &str,
    pattern: Option<&str>,
    data: &Value,
) -> LuaResult<Table> {
    let ev = lua.create_table()?;
    ev.set("id", id)?;
    ev.set("event", event)?;
    ev.set("match", pattern)?;
    ev.set("data", data.clone())?;
    Ok(ev)
}

/// Listen for one or more events. Returns an id you can pass to
/// `del_autocmd` later to remove the listener. Plugins can fire events of
/// their own with `exec_autocmds`.
///
/// Maki fires the events below. `data.session_id` says which session an event
/// is about. For `"SessionReset"` and `"SessionEnd"` that is the session being
/// left. `"FileIndexReady"` and `"ModeChanged"` have none.
///
/// - `"TurnStart"`: `data.text`, the message that started the turn. It is
///   empty for a turn woken by background work.
/// - `"TurnEnd"`: once per turn, before the next `"TurnStart"`. `data.reason`
///   is `"finished"`, `"max_tokens"`, `"max_turns"`, `"max_budget"`,
///   `"cancelled"`, or `"dropped"` when an `agent.user_message` layer refused
///   the message. `data.cost` is what the turn was billed, and
///   `data.list_cost` its list price without a subscription. `data.usage` has
///   `input_tokens`, `output_tokens`, `cache_read_input_tokens` and
///   `cache_creation_input_tokens`, where `input_tokens` leaves out cached
///   tokens. Also `data.context_size`, `data.context_window` and
///   `data.num_turns`, the number of model round trips.
/// - `"TurnError"`: `data.message`, the error text.
/// - `"TurnComplete"`: after each model response, before its tool calls run.
///   `data.message` is the response, shaped like a
///   [`maki.session.messages`](#maki-session-messages) entry. `data.usage` has
///   the fields of `"TurnEnd"`, for this response only. `data.duration_ms` is
///   how long the request took, without failed attempts. `data.ttft_ms` is the
///   time to the first output, absent when nothing was streamed. Tokens per
///   second is `1000 * output_tokens / (duration_ms - ttft_ms)`. Also
///   `data.context_window`, and `data.context_size` when known.
///
///   Subagents fire it too, with their task id in `data.id`, so skip events
///   with an `id` to watch only the main chat. You can pass the id as `task`
///   to `maki.session.notify` and `maki.session.request_compact`. The summary
///   request of a compaction also fires it, and nothing marks it as one. To
///   track cost, use `"TurnEnd"`.
/// - `"ToolStart"`: `data.tool_id` and `data.tool`.
/// - `"ToolDone"`: `data.tool_id`, `data.tool`, `data.is_error` and
///   `data.bytes`, the size of the text the model reads. A call that ran also
///   has `data.duration_ms` and `data.input`, the input after every
///   `tool.*.input` layer. A call that never ran, like a cancelled one, has
///   neither.
/// - `"AutoCompacting"`: `data.context_size` and `data.context_window` at
///   trigger time.
/// - `"CompactionDone"`: `data.context_size_before`,
///   `data.context_size_after`, `data.context_window`, and `data.summary`,
///   the text that replaced the history. `data.plugin` is the plugin whose
///   `agent.compact` layer wrote the summary, and is absent when maki wrote it.
/// - `"PlanReady"`: `data.path`, the absolute path of the plan shown for
///   review. Fires only where a UI shows it, each time the user is asked about a
///   changed plan. Pass `data.session_id` to `maki.plan.read` to read it.
/// - `"SessionFocusChanged"`: `data.previous_session_id`, absent on the
///   first focus at startup.
/// - `"SessionStatusChanged"`: `data.status` (`"working"`, `"needs_input"`,
///   or `"idle"`), `data.title` and `data.focused` (boolean). A
///   `"needs_input"` session also has `data.attention`, as in
///   `maki.session.live()`. Fires when `status` or `attention` changes, so
///   `"needs_input"` can come twice in a row. A session stays `"working"`
///   while a background task it waits on still runs.
/// - `"SessionTitleChanged"`: `data.title` and `data.focused` (boolean),
///   when the title changes (rename or auto-generation). Only the TUI fires
///   it. Elsewhere `maki.session.read` has the title a client set.
/// - `"SessionCwdChanged"`: `data.cwd`, the session's new working
///   directory, when `/cd` changes it.
/// - `"SessionReset"`: `/new` in the TUI, when it replaces the session. `"SessionEnd"`
///   follows.
/// - `"SessionRewound"`: a rewind cut the transcript. `maki.session.messages`
///   returns what is left of it.
/// - `"SessionEnd"`: `data.reason` and `data.deadline_ms`, see below.
/// - `"TaskStatusChanged"`: `data.id`, `data.name`, and `data.status`
///   (`"working"`, `"idle"`, `"done"`, `"error"`, or `"cancelled"`), when a subagent starts
///   or changes status. A task a plugin opened with `maki.agent.session`
///   also has `data.plugin`, and is `"idle"` between prompts. Finished tasks
///   of a reloaded session do not fire it.
/// - `"TaskStopped"`: `data.id`, when the user stops a task with Esc in its
///   tab or through `maki.task.stop`. A plugin task also has `data.plugin`,
///   and is already gone from `maki.agent.list()`. Use this event to drop work
///   you still have queued for the task. `"TaskStatusChanged"` can miss a task
///   that opens and stops within one frame.
/// - `"TaskFocusChanged"`: `data.id`, the task now on screen: `"main"` or a
///   subagent's id, as `ctx:task_id()` reports it.
/// - `"ModelChanged"`: `data.model` in the shape `maki.model.get` returns,
///   plus `data.previous_spec`. Does not fire at startup.
/// - `"JobStart"`, `"JobExit"`: session jobs only
///   (`scope = { session = ... }`). Both have `data.id`, `data.plugin` and
///   `data.shared`, true when other plugins may list the job. `"JobStart"`
///   adds `data.command`, and `data.name` for a named job. `"JobExit"` adds
///   `data.exit_code`, which is `-1` for a killed job.
/// - `"InputChanged"`: `data.text`, `data.cursor`, `data.anchor` and
///   `data.version`, as [`maki.ui.input`](#maki-ui-input) reports them. Fires
///   at most once per screen redraw, and when a tab takes focus.
///   `data.cursor_only` is true when the text did not change. `data.source`
///   names the plugin whose `maki.ui.input_edit` made the only change since
///   the last event, so a handler can skip its own edits. It is the
///   [package name](/docs/packages/#install-from-git) for a package, and
///   `"global/init.lua"` or `"project/init.lua"` for `init.lua` code.
///   [Marks](#input-marks) do not fire it, so a handler can call
///   `maki.ui.input_decorate` without looping.
/// - `"ModeChanged"`: `data.old_mode` and `data.new_mode`, each `"n"` or
///   `"i"`. Fires whenever `maki.fn.mode()` changes, also when a picker takes
///   the keyboard from the chat input. Like `"InputChanged"`, it fires only
///   with a UI.
/// - `"FileIndexReady"`: a walk started by `maki.fs.fuzzy_files` or the file
///   picker ended, so ask for the files again. `data.root` is the absolute
///   directory, absent when its path is not UTF-8. `data.files` is the number
///   of paths found. `data.crashed` or `data.truncated` is true when the list
///   is not complete. A cancelled walk does not fire it.
/// - `"AskPending"`: a session waits on a prompt that no attached client can
///   answer. `data.id` names it, and `data.kind` is `"permission"`,
///   `"question"` or `"auth"`. Also `data.tool` for a
///   permission, and `data.title` when the session has one. How long the
///   prompt waits is up to
///   [`unattended_asks`](/docs/configuration/#top-level). When that denies at
///   once, the event does not fire.
///
/// Conversation content needs the `session_read` permission. Without it the
/// events still arrive, but `"TurnStart"` and `"InputChanged"` have no
/// `data.text`, `"ToolDone"` no `data.input`, `"TurnComplete"` no
/// `data.message`, and `"CompactionDone"` no `data.summary`.
///
/// A subagent fires `"TurnComplete"` but no tool or other turn events. A
/// compaction started by `/compact` or `maki.session.request_compact` is not a
/// turn, so it fires no `"TurnStart"`, `"TurnEnd"` or `"TurnError"`.
///
/// A turn cut by Esc, a rewind or another client fires `"ToolDone"` with
/// `data.is_error` set for each call it was running, then `"TurnEnd"` with the
/// reason `"cancelled"`. When the TUI leaves a session during a turn (`/new`,
/// opening another session, closing the tab, `/reload` or a quit), it skips
/// these and fires `"SessionEnd"` at once.
///
/// In a `"TurnEnd"` handler, `maki.session.prompt` starts the next turn, and
/// `maki.session.read` has the finished one. Turn and tool events also fire
/// while the TUI waits for your `$EDITOR`, but what a handler asks of the TUI
/// then waits until the editor closes.
///
/// Use `"SessionEnd"` to clean up. It fires before the session's jobs are
/// killed, so handlers can still inspect them. `data.reason` is one of:
///
/// - `"reset"`: the TUI left the session for another one, with `/new` or a pick.
/// - `"load"`: no longer used. A tab that opens another session says `"reset"`.
/// - `"delete"`: the tab was closed, or an ACP client closed the session.
/// - `"replaced"`: an ACP client loaded the open session again.
/// - `"reload"`: `/reload` restarts the plugins, and the session goes on.
/// - `"shutdown"`: maki exits.
/// - `"completed"`: a headless run finished.
///
/// For the last four, the UI is already gone, so `maki.fn` calls that need it
/// fail. All handlers share one grace period, and `data.deadline_ms` is what
/// is left of it. Save your state with `maki.fs` right away and do not wait
/// for anything else. For the other reasons `data.deadline_ms` is nil.
///
/// A job started in a callback is killed when the callback returns. To avoid
/// that, wait for it with `jobwait` or start it with
/// `scope = { session = ... }`.
///
/// @param event string|string[] Event name or list of names.
/// @param opts table Options:
///   `callback` (function) called with an ev table `{ id, event, match, data }`.
///   `once` (boolean) remove the handler after it fires once (default false).
///   `pattern` (string|string[]) only fire when the pattern matches. `"*"` matches everything. Omit to match all.
/// @return (integer) Autocmd id.
/// @example
/// local id = maki.api.create_autocmd("TurnEnd", {
///   callback = function(ev)
///     print("turn ended: " .. ev.event)
///   end,
/// })
#[lua_fn]
fn create_autocmd(
    lua: &Lua,
    #[ctx] plugin: Arc<str>,
    #[ctx] reads_content: bool,
    event: Value,
    opts: Table,
) -> LuaResult<u64> {
    let events = parse_string_or_seq(event, EVENT_ARG_ERR)?;
    let callback: Function = opts.get("callback")?;
    let once: bool = opts.opt_bool("once").unwrap_or(false);
    let patterns = match opts.get::<Value>("pattern")? {
        Value::Nil => None,
        v => Some(parse_string_or_seq(v, PATTERN_ARG_ERR)?),
    };
    let id = NEXT_AUTOCMD_ID.fetch_add(1, Ordering::Relaxed);
    let mut store = lua
        .app_data_mut::<AutocmdStore>()
        .ok_or_else(|| mlua::Error::runtime("autocmd store not initialized"))?;
    for event in events {
        store.register(
            event,
            AutocmdEntry {
                id,
                callback: callback.clone(),
                plugin: Arc::clone(&plugin),
                once,
                patterns: patterns.clone(),
                reads_content,
            },
        );
    }
    Ok(id)
}

/// Remove a previously registered autocmd. Does nothing if the {id}
/// does not exist.
///
/// @param id integer Id returned by `create_autocmd`.
/// @return
/// @example
/// maki.api.del_autocmd(id)
#[lua_fn]
fn del_autocmd(lua: &Lua, id: u64) -> LuaResult<()> {
    if let Some(mut store) = lua.app_data_mut::<AutocmdStore>() {
        store.remove(id);
    }
    Ok(())
}

/// Fire one or more events manually. Every matching autocmd callback
/// runs to completion before this function returns.
///
/// A handler may suspend, so this call may too.
///
/// @param event string|string[] Event name or list of names to fire.
/// @param opts table? Options:
///   `pattern` (string) passed to callbacks as `ev.match`.
///   `data` (any) arbitrary value passed as `ev.data`.
/// @return
/// @example
/// maki.api.exec_autocmds("MyEvent", {
///   pattern = "init",
///   data = { msg = "hello" },
/// })
#[lua_fn]
async fn exec_autocmds(lua: Lua, event: Value, opts: Option<Table>) -> LuaResult<()> {
    let events = parse_string_or_seq(event, EVENT_ARG_ERR)?;
    let (pattern, data) = match opts {
        Some(opts) => {
            let pattern = match opts.get::<Value>("pattern")? {
                Value::Nil => None,
                Value::String(s) => Some(s.to_str()?.to_owned()),
                _ => return Err(mlua::Error::runtime("pattern must be a string")),
            };
            (pattern, opts.get::<Value>("data")?)
        }
        None => (None, Value::Nil),
    };
    // Handlers run for whichever session the caller runs for.
    let session = Lineage::current(&lua).session;
    for event in events {
        dispatch(
            lua.clone(),
            event,
            pattern.clone(),
            data.clone(),
            None,
            session,
        )
        .await;
    }
    Ok(())
}

lua_table! {
    extend "maki.api" => pub(crate) fn add_autocmd_methods(plugin: Arc<str>, reads_content: bool), DOCS [
        create_autocmd(plugin, reads_content), del_autocmd, exec_autocmds,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    #[test_case(None, None => true ; "no_patterns_no_fired")]
    #[test_case(None, Some("x") => true ; "no_patterns_with_fired")]
    #[test_case(Some(&["*"]), None => true ; "wildcard_no_fired")]
    #[test_case(Some(&["a", "*"]), Some("z") => true ; "wildcard_among_others")]
    #[test_case(Some(&["a", "b"]), Some("b") => true ; "fired_in_patterns")]
    #[test_case(Some(&["a", "b"]), Some("c") => false ; "fired_not_in_patterns")]
    #[test_case(Some(&["a"]), None => false ; "patterns_but_no_fired")]
    fn match_rule(patterns: Option<&[&str]>, fired: Option<&str>) -> bool {
        let owned = patterns.map(|ps| ps.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        pattern_matches(owned.as_deref(), fired)
    }
}
