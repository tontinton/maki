//! Subagent sessions under a call that moved to the background: they report
//! to the chat, outlive the run that started them, and stop by their own id.

#![allow(clippy::disallowed_methods)]

mod common;

use std::iter;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use common::{Chat, Parked, WAIT, call_ctx, done_text, exec, next_task_done, request_move};
use maki_agent::cancel::{CancelToken, CancelTrigger};
use maki_agent::tools::ToolRegistry;
use maki_agent::tools::test_support::stub_ctx;
use maki_agent::{AgentEvent, AgentMode, CancelMap, Envelope, SubagentInfo, ToolDoneEvent};
use maki_lua::test_support::wait_next;
use maki_lua::{MoveOutcome, PluginHost, UiAction};
use maki_storage::id::MakiId;
use serde_json::json;
use test_case::test_case;
use tokio::sync::mpsc::UnboundedReceiver;

const PLUGIN: &str = "session_move_test";
const CALL_ID: &str = "toolu_session_move";
const SUB: &str = "sub";
const OUTER: &str = "outer";
const OPENED: &str = "opened";
const RESULT: &str = "subagent answer";
const ANSWER: &str = "answer: subagent answer";
const PROMPT_STOPPED: &str = "prompt failed: stopped by user";

const SRC: &str = r#"
local opened = {}
local function tool(name, handler)
  maki.api.register_tool({
    name = name,
    description = name,
    schema = { type = "object", properties = {} },
    audiences = { "main" },
    handler = handler,
  })
end

local function subagent(ctx)
  local sess, err = maki.agent.session(ctx, {})
  if not sess then
    return "open failed: " .. err
  end
  opened[#opened + 1] = sess:id()
  local result, prompt_err = sess:prompt("go")
  sess:close()
  if prompt_err then
    return "prompt failed: " .. prompt_err
  end
  return "answer: " .. result.text
end

tool("sub", function(_, ctx)
  ctx:on_background(function() return "sub moved" end)
  return subagent(ctx)
end)

tool("nested", function(_, ctx)
  return subagent(ctx)
end)

tool("outer", function(_, ctx)
  ctx:on_background(function() return "outer moved" end)
  local out, err = maki.agent.call_tool(ctx, "nested", {})
  return out or ("nested failed: " .. tostring(err))
end)

tool("opened", function()
  return table.concat(opened, ",")
end)
"#;

struct Host {
    reg: Arc<ToolRegistry>,
    host: PluginHost,
    ui: UnboundedReceiver<UiAction>,
}

impl Host {
    fn new() -> Self {
        let reg = Arc::new(ToolRegistry::new());
        let mut host = PluginHost::new(Arc::clone(&reg)).unwrap();
        host.load_source(PLUGIN, SRC).unwrap();
        let ui = host.take_ui_action_rx().unwrap();
        Self { reg, host, ui }
    }

    fn request(&self, chat: &Chat) -> MoveOutcome {
        request_move(&self.host.event_handle(), chat.id, CALL_ID)
    }

    /// The `ui_id` of every session the plugin opened so far.
    fn opened(&self) -> String {
        let (out, failed) = done_text(&exec(
            &self.reg,
            OPENED,
            json!({}),
            &stub_ctx(&AgentMode::Build),
        ));
        assert!(!failed, "{out}");
        out
    }

    /// The moved call's final reply.
    fn task_done(&mut self) -> ToolDoneEvent {
        next_task_done(&mut self.ui)
    }
}

struct Running {
    events: UnboundedReceiver<Envelope>,
    call: JoinHandle<ToolDoneEvent>,
    run: CancelTrigger,
    /// The run's `subagent_cancels`, which run end drains.
    cancels: Arc<CancelMap<String>>,
}

impl Running {
    /// A model call of {tool} on its own thread, as dispatch makes it: one
    /// scope under the run token, in the chat {chat}.
    fn start(host: &Host, chat: MakiId, tool: &str, parked: &Parked) -> Self {
        let (run, run_token) = CancelToken::new();
        let (mut ctx, events) = call_ctx(&host.reg, chat, &run_token, CALL_ID);
        ctx.provider = Arc::clone(&parked.provider);
        let cancels = Arc::clone(&ctx.subagent_cancels);
        let reg = Arc::clone(&host.reg);
        let tool = tool.to_owned();
        let call = thread::spawn(move || exec(&reg, &tool, json!({}), &ctx));
        Self {
            events,
            call,
            run,
            cancels,
        }
    }
}

/// Waits for the next word of a subagent. Its relay is a task of its own, so
/// what the subagent did already says nothing of what the stream holds.
fn next_from_subagent(events: &mut UnboundedReceiver<Envelope>) -> (SubagentInfo, AgentEvent) {
    loop {
        let envelope = wait_next(events, WAIT).expect("the subagent must speak on the stream");
        if let Some(info) = envelope.subagent {
            return (info, envelope.event);
        }
    }
}

/// The run that started the call ends after the move: its token fires and
/// its `subagent_cancels` drain. The subagent finishes its turn anyway, and
/// that turn still reaches the stream of the chat under the subagent's stamp.
#[test]
fn a_moved_subagent_outlives_its_run_and_reports_to_the_chat() {
    let mut host = Host::new();
    let chat = Chat::live();
    let parked = Parked::new(RESULT);
    let running = Running::start(&host, chat.id, SUB, &parked);
    parked.wait_started();
    assert_eq!(host.request(&chat), MoveOutcome::Moved);
    let Running {
        mut events,
        call,
        run,
        cancels,
    } = running;
    assert!(call.join().expect("call thread").backgrounded);

    run.cancel();
    cancels.cancel_all();
    parked.release.send(()).unwrap();

    assert_eq!(done_text(&host.task_done()), (ANSWER.to_owned(), false));
    let relayed: Vec<AgentEvent> = iter::from_fn(|| Some(next_from_subagent(&mut events).1))
        .take_while(|event| !matches!(event, AgentEvent::Done { .. }))
        .collect();
    assert!(
        relayed
            .iter()
            .any(|event| matches!(event, AgentEvent::TurnComplete(_))),
        "the run must bill its turn before it ends: {relayed:?}"
    );
    assert_eq!(chat.mailbox.drain().len(), 1);
}

#[test]
fn an_unmoved_subagent_ends_with_its_run() {
    let host = Host::new();
    let chat = Chat::live();
    let parked = Parked::new(RESULT);
    let running = Running::start(&host, chat.id, SUB, &parked);
    parked.wait_started();

    running.run.cancel();

    assert!(!running.call.join().expect("call thread").backgrounded);
    assert!(chat.mailbox.drain().is_empty());
}

/// A subagent nested in a call names that call from its first word, which is
/// how a client knows to keep it once the call moves, however quiet it is.
#[test]
fn a_nested_subagent_names_the_call_it_goes_with() {
    let mut host = Host::new();
    let chat = Chat::live();
    let parked = Parked::new(RESULT);
    let running = Running::start(&host, chat.id, OUTER, &parked);
    parked.wait_started();
    assert_eq!(host.request(&chat), MoveOutcome::Moved);
    let Running {
        mut events, call, ..
    } = running;
    assert!(call.join().expect("call thread").backgrounded);

    let (info, _) = next_from_subagent(&mut events);
    assert_eq!(info.parent_tool_use_id, host.opened());
    assert_eq!(info.parent_call.as_deref(), Some(CALL_ID));
    assert_eq!(info.plugin.as_deref(), Some(PLUGIN));

    parked.release.send(()).unwrap();
    host.task_done();
}

/// Esc in the adopted tab stops the subagent by its own id while its turn
/// is parked, so only the stop can end the call. A subagent nested in a
/// moved call stops alone, and the call finishes with what it got: a prompt
/// that knows the user stopped it.
#[test_case(SUB, None ; "a_top_level_task")]
#[test_case(OUTER, Some(PROMPT_STOPPED) ; "a_subagent_nested_in_a_moved_call")]
fn stopping_an_adopted_subagent_by_its_id_stops_it(tool: &str, reply: Option<&str>) {
    let mut host = Host::new();
    let chat = Chat::live();
    let parked = Parked::new(RESULT);
    let running = Running::start(&host, chat.id, tool, &parked);
    parked.wait_started();
    assert_eq!(host.request(&chat), MoveOutcome::Moved);
    assert!(running.call.join().expect("call thread").backgrounded);

    let id = host.opened();
    if reply.is_none() {
        assert_eq!(id, CALL_ID);
    }
    host.host.event_handle().stop_task(chat.id, &id);

    let done = host.task_done();
    if let Some(reply) = reply {
        assert_eq!(done.output.as_text(), reply);
    }
}
