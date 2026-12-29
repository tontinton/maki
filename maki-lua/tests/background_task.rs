//! Calls that move themselves with `ctx:background()`: the real task plugin
//! asked to run in the background, and the `agent` gate on the move.
//! Model selection inherits the test provider; the session APIs stay real.

mod common;

use std::sync::Arc;
use std::sync::mpsc::sync_channel;
use std::thread;

use common::{
    Chat, Parked, WAIT, call_ctx, done_text, exec, next_event, next_task_event, poll_until,
    request_move,
};
use maki_agent::permissions::PermissionManager;
use maki_agent::tools::ToolRegistry;
use maki_agent::{
    AgentEvent, CancelToken, Cutter, EndReason, Envelope, PermissionsConfig, SessionMailbox,
    ToolDoneEvent,
};
use maki_config::ProjectConfig;
use maki_lua::test_support::{BundledLoad, load_source_as_bundled, wait_next};
use maki_lua::{Interaction, MoveOutcome, Permission, PluginHost, PluginPermissions, UiAction};
use maki_providers::ContentBlock;
use maki_storage::id::MakiId;
use serde_json::{Value, json};
use tempfile::TempDir;
use test_case::test_case;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::unbounded_channel;

const TASK_PLUGIN: &str = "task";
const GUARDED_PLUGIN: &str = "guarded_tool_test";
const MOVER_PLUGIN: &str = "self_mover_test";
const TASK_TOOL: &str = "task";
const MOVER_TOOL: &str = "self_mover";
const DEADLINE_MOVER_TOOL: &str = "deadline_mover";
const CALL_ID: &str = "toolu_background_task";
const SECOND_CALL_ID: &str = "toolu_background_task_second";
const GUARDED_CALL_ID: &str = "toolu_guarded";
const GUARDED_TOOL: &str = "guarded";
const NAME: &str = "find the answer";
const PROMPT: &str = "Find the answer";
const RESULT: &str = "background answer";
const MOVED_RECEIPT: &str = "Subagent find the answer";
const MOVER_RECEIPT: &str = "mover moved";
const MOVER_FINAL: &str = "true: nil";
const DEFAULT_SLOTS: u64 = 8;
const MESSAGE_TOOL: &str = "task_message";
const STOP_TOOL: &str = "task_stop";
const MESSAGE_CALL_ID: &str = "toolu_message";
const MESSAGE: &str = "the user added an IOC, check it too";
const QUEUED: &str = "Message queued for find the answer.";
const INTERRUPTED: &str = "Interrupted find the answer with the message.";
const NOT_RUNNING: &str = "no running background subagent with id";
const INTERRUPT_OPEN: &str = "<parent-interrupt>";
const INIT: &str = include_str!("../../plugins/task/init.lua");
const BATCH: &str = include_str!("../../plugins/batch/init.lua");
const BATCH_PLUGIN: &str = "batch";
const BATCH_TOOL: &str = "batch";
const SECOND_NAME: &str = "check the logs";
const LISTED_TASK: &str = "- task (task ";
const NAMED_SECTION: &str = "## task (task ";
const NESTED_STOPPED: &str = "Stopped. What it did so far arrives later as the result of task ";

// Mirrors of the runtime's wording.
const MOVED_AS_ASKED: &str = "Started in the background as asked";
const AGENT_DENIED: &str = "permission denied: 'agent' not granted";
const TIMED_OUT: &str = "timed out after";
const UNATTENDED: &str = "no one can answer a permission prompt";
const SUBAGENT_SELF_MOVE: &str =
    "background: a subagent's tool call only moves when the user moves it";
const SUBAGENT_TASK_ID: &str = "toolu_subagent";
const NESTED_CALL: &str = "background is ignored for a call inside batch or another tool; \
     call the tool directly to run it in the background";
const NO_LIVE_CHAT: &str = "no live chat";
const BACKGROUND_OFF: &str = "background tasks are turned off here (--background-timeout 0)";

/// A tool only a subagent sees, whose every call needs the user's answer.
const GUARDED_SRC: &str = r#"
maki.api.register_tool({
  name = "guarded",
  description = "needs a yes from the user",
  schema = { type = "object", properties = { target = { type = "string" } } },
  audiences = { "research_sub" },
  permission = "run",
  permission_scopes = "target",
  handler = function()
    return "ran"
  end,
})
"#;

const MOVER_SRC: &str = r#"
local parked
maki.api.register_tool({
  name = "self_mover",
  description = "moves itself to the background",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  handler = function(_, ctx)
    ctx:on_background(function()
      return "mover moved"
    end)
    local ok, err = ctx:background()
    return tostring(ok) .. ": " .. tostring(err)
  end,
})
maki.api.register_tool({
  name = "deadline_mover",
  description = "moves itself when its deadline passes",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  handler = function(_, ctx)
    ctx:on_background(function()
      return "mover moved"
    end)
    ctx:set_deadline(0, { expire = "background" })
    maki.async.await(1, function(resume) parked = resume end)
  end,
})
"#;

struct Host {
    reg: Arc<ToolRegistry>,
    host: PluginHost,
    ui: UnboundedReceiver<UiAction>,
}

impl Host {
    fn attached(reg: Arc<ToolRegistry>, mut host: PluginHost) -> Self {
        let ui = host.take_ui_action_rx().unwrap();
        Self { reg, host, ui }
    }

    /// The real task plugin with `background` exposed.
    fn task(reg: Arc<ToolRegistry>) -> Self {
        Self::task_with_slots(reg, DEFAULT_SLOTS)
    }

    fn task_with_slots(reg: Arc<ToolRegistry>, slots: u64) -> Self {
        Self::task_with_opts(reg, true, slots)
    }

    fn task_with_opts(reg: Arc<ToolRegistry>, allow_background: bool, slots: u64) -> Self {
        Self::task_on(reg, Interaction::Tty, allow_background, slots)
    }

    /// The task plugin under a headless driver (ACP, `-p`): no tabs.
    fn headless_task(reg: Arc<ToolRegistry>) -> Self {
        Self::task_on(reg, Interaction::None, true, DEFAULT_SLOTS)
    }

    fn task_on(
        reg: Arc<ToolRegistry>,
        interaction: Interaction,
        allow_background: bool,
        slots: u64,
    ) -> Self {
        let host = PluginHost::start(Arc::clone(&reg), interaction, true).unwrap();
        load_source_as_bundled(
            &host,
            TASK_PLUGIN,
            &task_source(),
            BundledLoad {
                opts: serde_json::Map::from_iter([
                    ("allow_background".into(), json!(allow_background)),
                    ("max_concurrent".into(), json!(slots)),
                ]),
                ..BundledLoad::default()
            },
        )
        .unwrap();
        Self::attached(reg, host)
    }

    fn mover(agent: bool) -> Self {
        let reg = Arc::new(ToolRegistry::new());
        let host = PluginHost::new(Arc::clone(&reg)).unwrap();
        let mut permissions = PluginPermissions::trusted();
        permissions.set(Permission::Agent, agent);
        host.load_source_with_permissions(MOVER_PLUGIN, MOVER_SRC, permissions)
            .unwrap();
        Self::attached(reg, host)
    }

    /// The final reply of the moved call, as its task tab gets it.
    fn task_done(&mut self) -> ToolDoneEvent {
        self.task_dones(&[CALL_ID]).remove(0)
    }

    /// The final replies of {ids}, in that order, whichever ends first.
    fn task_dones(&mut self, ids: &[&str]) -> Vec<ToolDoneEvent> {
        let mut found: Vec<Option<ToolDoneEvent>> = ids.iter().map(|_| None).collect();
        while found.iter().any(Option::is_none) {
            let envelope = next_task_event(&mut self.ui);
            if let (AgentEvent::ToolDone(done), None) = (envelope.event, envelope.subagent)
                && let Some(slot) = ids.iter().position(|id| *id == done.id)
            {
                found[slot] = Some(*done);
            }
        }
        found.into_iter().flatten().collect()
    }

    /// Waits for the moved subagent to ask the user, failing if it ends first.
    fn wait_permission_request(&mut self) {
        loop {
            let envelope = next_task_event(&mut self.ui);
            match (envelope.event, envelope.subagent) {
                (AgentEvent::PermissionRequest { .. }, _) => return,
                (AgentEvent::ToolDone(done), None) if done.id == CALL_ID => {
                    panic!("the task ended without asking: {}", done.output.as_text())
                }
                _ => {}
            }
        }
    }
}

fn task_source() -> String {
    format!(
        r#"
maki.agent.resolve_model = function() return {{}} end
{INIT}
"#
    )
}

fn task_input() -> Value {
    json!({ "description": NAME, "prompt": PROMPT, "background": true })
}

/// Sends {MESSAGE} to task {id} as a model call of chat {chat}.
fn message(host: &Host, chat: MakiId, id: &str, interrupt: bool) -> (String, bool) {
    let (_run, run_token) = CancelToken::new();
    let (ctx, _events) = call_ctx(&host.reg, chat, &run_token, MESSAGE_CALL_ID);
    done_text(&exec(
        &host.reg,
        MESSAGE_TOOL,
        json!({ "id": id, "message": MESSAGE, "interrupt": interrupt }),
        &ctx,
    ))
}

fn assert_refused(host: &Host, chat: MakiId, id: &str) {
    let (output, failed) = message(host, chat, id, false);
    assert!(failed && output.starts_with(NOT_RUNNING), "{output}");
}

/// The provider stays parked until released, so the receipt coming back at
/// all means the call did not wait for its subagent.
#[test]
fn a_background_task_returns_a_receipt_and_its_reply_arrives_as_the_notice() {
    let mut host = Host::task(Arc::new(ToolRegistry::new()));
    let chat = Chat::live();
    let parked = Parked::new(RESULT);
    let (_run, run_token) = CancelToken::new();
    let (mut ctx, _events) = call_ctx(&host.reg, chat.id, &run_token, CALL_ID);
    ctx.provider = Arc::clone(&parked.provider);

    let result = exec(&host.reg, TASK_TOOL, task_input(), &ctx);

    assert!(result.backgrounded);
    let (receipt, failed) = done_text(&result);
    assert!(!failed, "{receipt}");
    assert!(receipt.starts_with(MOVED_RECEIPT), "{receipt}");
    assert!(receipt.contains(MOVED_AS_ASKED), "{receipt}");

    parked.wait_started();
    parked.release.send(()).unwrap();
    assert_eq!(done_text(&host.task_done()), (RESULT.to_owned(), false));
    let notices = chat.mailbox.drain();
    assert_eq!(notices.len(), 1);
    let notice = notices[0].first_text_content().unwrap();
    assert!(notice.contains(RESULT), "{notice}");
}

/// The move comes before the wait for a slot, so a full house does not hold
/// the model's turn. The second task keeps waiting in the background.
#[test]
fn a_background_task_waiting_for_a_slot_returns_its_receipt_at_once() {
    let mut host = Host::task_with_slots(Arc::new(ToolRegistry::new()), 1);
    let chat = Chat::live();
    let parked = Parked::new(RESULT);
    let (_run, run_token) = CancelToken::new();
    let (mut first, _first_events) = call_ctx(&host.reg, chat.id, &run_token, CALL_ID);
    first.provider = Arc::clone(&parked.provider);
    let (mut second, _second_events) = call_ctx(&host.reg, chat.id, &run_token, SECOND_CALL_ID);
    second.provider = Arc::clone(&parked.provider);

    assert!(exec(&host.reg, TASK_TOOL, task_input(), &first).backgrounded);
    parked.wait_started();

    let reg = Arc::clone(&host.reg);
    let (receipt_tx, receipt_rx) = sync_channel(1);
    let waiter = thread::spawn(move || {
        receipt_tx
            .send(exec(&reg, TASK_TOOL, task_input(), &second))
            .ok();
    });
    let result = receipt_rx
        .recv_timeout(WAIT)
        .expect("the receipt must not wait for a free slot");
    waiter.join().expect("waiter thread");

    assert!(result.backgrounded);
    let (receipt, failed) = done_text(&result);
    assert!(!failed, "{receipt}");
    assert!(receipt.starts_with(MOVED_RECEIPT), "{receipt}");
    assert!(parked.started.try_recv().is_err(), "the slot is still held");

    parked.release.send(()).unwrap();
    parked.release.send(()).unwrap();
    for done in host.task_dones(&[CALL_ID, SECOND_CALL_ID]) {
        assert_eq!(done_text(&done), (RESULT.to_owned(), false));
    }
}

/// A ctx session has its own answer channel, so its prompt reaches the user.
/// One opened inside another subagent is denied instead, because the answer
/// would go to the outer one. The subagent dispatches through the global
/// registry, so the tools live there.
#[test_case(false ; "top_level_session_asks_the_user")]
#[test_case(true ; "nested_session_is_denied_as_unattended")]
fn a_subagent_asks_for_permission_only_where_the_answer_comes_back(nested: bool) {
    let reg = Arc::clone(ToolRegistry::global_arc());
    let mut host = Host::task(Arc::clone(&reg));
    host.host.load_source(GUARDED_PLUGIN, GUARDED_SRC).unwrap();
    let chat = Chat::live();
    let project = TempDir::new().unwrap();
    let (_run, run_token) = CancelToken::new();
    let (mut ctx, mut events) = call_ctx(&reg, chat.id, &run_token, CALL_ID);
    // The rest of `Parked` drops here, and without a release sender no turn
    // waits.
    ctx.provider = Parked::with_first_turn(
        RESULT,
        Some(ContentBlock::tool_use(
            GUARDED_CALL_ID,
            GUARDED_TOOL,
            json!({ "target": "x" }),
        )),
    )
    .provider;
    ctx.permissions = Arc::new(PermissionManager::new(
        PermissionsConfig::default(),
        project.path().to_owned(),
        ProjectConfig::discover(project.path()),
        Arc::default(),
    ));
    let (_answer_tx, answer_rx) = unbounded_channel::<String>();
    ctx.user_response_rx = Some(Arc::new(AsyncMutex::new(answer_rx)));
    if nested {
        ctx.task_id = Some(Arc::from(SUBAGENT_TASK_ID));
    }

    let result = exec(&reg, TASK_TOOL, task_input(), &ctx);

    if nested {
        let guarded = next_event(&mut events, |event| match event {
            AgentEvent::ToolDone(done) if done.id == GUARDED_CALL_ID => Some(done),
            _ => None,
        });
        let (reply, failed) = done_text(&guarded);
        assert!(failed && reply.contains(UNATTENDED), "{reply}");
    } else {
        assert!(result.backgrounded);
        host.wait_permission_request();
        host.host
            .event_handle()
            .cancel_plugin_session(chat.id, CALL_ID);
        host.task_done();
    }
}

/// Moving itself makes the result wake the chat, the price of
/// `notify{ wake = true }`, so it takes the same `agent` grant.
#[test_case(true ; "with_agent_it_moves")]
#[test_case(false ; "without_agent_it_stays")]
fn ctx_background_needs_the_agent_permission(agent: bool) {
    let mut host = Host::mover(agent);
    let chat = Chat::live();
    let (_run, run_token) = CancelToken::new();
    let (ctx, _events) = call_ctx(&host.reg, chat.id, &run_token, CALL_ID);

    let result = exec(&host.reg, MOVER_TOOL, json!({}), &ctx);

    assert_eq!(result.backgrounded, agent);
    let (reply, failed) = done_text(&result);
    assert!(!failed, "{reply}");
    if agent {
        assert!(reply.starts_with(MOVER_RECEIPT), "{reply}");
        assert_eq!(
            done_text(&host.task_done()),
            (MOVER_FINAL.to_owned(), false)
        );
    } else {
        assert!(reply.contains(AGENT_DENIED), "{reply}");
        assert!(chat.mailbox.drain().is_empty());
    }
}

/// A deadline that expires to the background is a self-move all the same.
#[test_case(true ; "with_agent_it_moves")]
#[test_case(false ; "without_agent_it_times_out")]
fn a_background_deadline_needs_the_agent_permission(agent: bool) {
    let host = Host::mover(agent);
    let chat = Chat::live();
    let (_run, run_token) = CancelToken::new();
    let (ctx, _events) = call_ctx(&host.reg, chat.id, &run_token, CALL_ID);

    let result = exec(&host.reg, DEADLINE_MOVER_TOOL, json!({}), &ctx);

    assert_eq!(result.backgrounded, agent);
    let (reply, failed) = done_text(&result);
    if agent {
        assert!(reply.starts_with(MOVER_RECEIPT), "{reply}");
    } else {
        assert!(failed && reply.contains(TIMED_OUT), "{reply}");
        assert!(chat.mailbox.unsettled().is_empty());
    }
}

/// A subagent waits for its moved calls, so only the user moves one.
#[test]
fn ctx_background_refuses_a_subagents_call() {
    let host = Host::mover(true);
    let chat = Chat::live();
    let subagent = SessionMailbox::register(MakiId::generate());
    let (_run, run_token) = CancelToken::new();
    let (mut ctx, _events) = call_ctx(&host.reg, chat.id, &run_token, CALL_ID);
    ctx.task_id = Some(Arc::from(SUBAGENT_TASK_ID));
    ctx.mailbox = Some(subagent.clone());

    let result = exec(&host.reg, MOVER_TOOL, json!({}), &ctx);

    assert!(!result.backgrounded);
    assert_eq!(
        done_text(&result),
        (format!("nil: {SUBAGENT_SELF_MOVE}"), false)
    );
    assert!(subagent.unsettled().is_empty());
}

/// A call nested in batch shares the batch's scope but has no id of its own,
/// and the model has to learn to make it a direct call instead.
#[test]
fn ctx_background_refuses_a_call_nested_in_another_tool() {
    let host = Host::mover(true);
    let chat = Chat::live();
    let (_run, run_token) = CancelToken::new();
    let (mut ctx, _events) = call_ctx(&host.reg, chat.id, &run_token, CALL_ID);
    ctx.tool_use_id = None;

    let result = exec(&host.reg, MOVER_TOOL, json!({}), &ctx);

    assert!(!result.backgrounded);
    assert_eq!(done_text(&result), (format!("nil: {NESTED_CALL}"), false));
}

/// A session that is up without a seed runs with background work off, which
/// the model must not read as a missing chat.
#[test_case(false, NO_LIVE_CHAT ; "no_live_chat")]
#[test_case(true, BACKGROUND_OFF ; "background_off")]
fn ctx_background_without_a_seed_names_the_cause(session_up: bool, reason: &str) {
    let host = Host::mover(true);
    let chat = MakiId::generate();
    let _mailbox = session_up.then(|| SessionMailbox::register(chat));
    let (_run, run_token) = CancelToken::new();
    let (ctx, _events) = call_ctx(&host.reg, chat, &run_token, CALL_ID);

    let result = exec(&host.reg, MOVER_TOOL, json!({}), &ctx);

    assert!(!result.backgrounded);
    assert_eq!(done_text(&result), (format!("nil: {reason}"), false));
}

/// The receipt names the id `task_message` takes, and the subagent reads the
/// message as an interrupt from its parent once its current turn ends.
#[test]
fn a_message_reaches_a_running_background_task_at_its_next_turn() {
    let mut host = Host::task(Arc::new(ToolRegistry::new()));
    let chat = Chat::live();
    let parked = Parked::new(RESULT);
    let (_run, run_token) = CancelToken::new();
    let (mut ctx, _events) = call_ctx(&host.reg, chat.id, &run_token, CALL_ID);
    ctx.provider = Arc::clone(&parked.provider);

    let (receipt, _) = done_text(&exec(&host.reg, TASK_TOOL, task_input(), &ctx));
    assert!(receipt.contains(CALL_ID), "{receipt}");
    parked.wait_started();
    assert_eq!(parked.user_turns.recv().unwrap(), [PROMPT]);

    assert_eq!(
        message(&host, chat.id, CALL_ID, false),
        (QUEUED.to_owned(), false)
    );
    parked.release.send(()).unwrap();
    parked.wait_started();
    let [interrupt] = &parked.user_turns.recv().unwrap()[..] else {
        panic!("the message should land alone");
    };
    assert!(
        interrupt.starts_with(INTERRUPT_OPEN) && interrupt.contains(MESSAGE),
        "{interrupt}"
    );
    parked.release.send(()).unwrap();
    assert_eq!(done_text(&host.task_done()), (RESULT.to_owned(), false));
    assert_refused(&host, chat.id, CALL_ID);
}

/// A task still waiting for a slot has opened its session but not prompted
/// it, so the message waits and the first request carries it just before the
/// prompt.
#[test]
fn a_message_to_a_task_waiting_for_a_slot_rides_with_its_first_prompt() {
    let mut host = Host::task_with_slots(Arc::new(ToolRegistry::new()), 1);
    let chat = Chat::live();
    let parked = Parked::new(RESULT);
    let (_run, run_token) = CancelToken::new();
    let (mut first, _first_events) = call_ctx(&host.reg, chat.id, &run_token, CALL_ID);
    first.provider = Arc::clone(&parked.provider);
    let (mut second, _second_events) = call_ctx(&host.reg, chat.id, &run_token, SECOND_CALL_ID);
    second.provider = Arc::clone(&parked.provider);

    assert!(exec(&host.reg, TASK_TOOL, task_input(), &first).backgrounded);
    parked.wait_started();
    assert!(exec(&host.reg, TASK_TOOL, task_input(), &second).backgrounded);

    assert_eq!(
        message(&host, chat.id, SECOND_CALL_ID, false),
        (QUEUED.to_owned(), false)
    );
    parked.release.send(()).unwrap();
    parked.wait_started();
    parked.release.send(()).unwrap();
    let turns: Vec<_> = parked.user_turns.try_iter().collect();
    assert_eq!(turns, [vec![PROMPT], vec![MESSAGE, PROMPT]]);
    host.task_dones(&[CALL_ID, SECOND_CALL_ID]);
}

/// An interrupt does not wait for the turn to end: the parked reply is cut,
/// and the same prompt goes on with the message.
#[test]
fn an_interrupt_cuts_a_background_tasks_turn_and_it_goes_on() {
    let mut host = Host::task(Arc::new(ToolRegistry::new()));
    let chat = Chat::live();
    let parked = Parked::new(RESULT);
    let (_run, run_token) = CancelToken::new();
    let (mut ctx, _events) = call_ctx(&host.reg, chat.id, &run_token, CALL_ID);
    ctx.provider = Arc::clone(&parked.provider);

    assert!(exec(&host.reg, TASK_TOOL, task_input(), &ctx).backgrounded);
    parked.wait_started();
    assert_eq!(parked.user_turns.recv().unwrap(), [PROMPT]);

    assert_eq!(
        message(&host, chat.id, CALL_ID, true),
        (INTERRUPTED.to_owned(), false)
    );
    parked.wait_started();
    let turn = parked.user_turns.recv().unwrap();
    let interrupt = turn.last().expect("the request closes on the interrupt");
    assert!(
        interrupt.starts_with(INTERRUPT_OPEN) && interrupt.contains(MESSAGE),
        "{interrupt}"
    );
    parked.release.send(()).unwrap();
    assert_eq!(done_text(&host.task_done()), (RESULT.to_owned(), false));
}

/// A user stop does not wait for the task to end, and the message must not
/// queue for a prompt that is already unwinding.
#[test]
fn a_message_is_refused_by_a_task_the_user_just_stopped() {
    let mut host = Host::task(Arc::new(ToolRegistry::new()));
    let chat = Chat::live();
    let parked = Parked::new(RESULT);
    let (_run, run_token) = CancelToken::new();
    let (mut ctx, _events) = call_ctx(&host.reg, chat.id, &run_token, CALL_ID);
    ctx.provider = Arc::clone(&parked.provider);

    assert!(exec(&host.reg, TASK_TOOL, task_input(), &ctx).backgrounded);
    parked.wait_started();

    host.host
        .event_handle()
        .cancel_plugin_session(chat.id, CALL_ID);
    assert_refused(&host, chat.id, CALL_ID);
    host.task_done();
}

/// Only the chat that started a task reaches it.
#[test]
fn a_message_is_refused_by_tasks_the_caller_cannot_reach() {
    let host = Host::task(Arc::new(ToolRegistry::new()));
    let chat = Chat::live();
    let other = Chat::live();
    let parked = Parked::new(RESULT);
    let (_run, run_token) = CancelToken::new();
    let (mut ctx, _events) = call_ctx(&host.reg, chat.id, &run_token, CALL_ID);
    ctx.provider = Arc::clone(&parked.provider);

    assert!(exec(&host.reg, TASK_TOOL, task_input(), &ctx).backgrounded);
    parked.wait_started();

    assert_refused(&host, other.id, CALL_ID);
    assert_refused(&host, chat.id, SECOND_CALL_ID);
    let mut agent = chat.seed.tool_context(CancelToken::none());
    agent.mailbox = Some(chat.mailbox.clone());
    exec(&host.reg, STOP_TOOL, json!({ "id": CALL_ID }), &agent);
    assert_refused(&host, chat.id, CALL_ID);
}

/// Ctrl+B still moves a blocking task with `allow_background` off, where
/// `task_message` is not offered.
#[test]
fn a_task_moved_without_allow_background_has_no_message_tool_and_still_reports() {
    let mut host = Host::task_with_opts(Arc::new(ToolRegistry::new()), false, DEFAULT_SLOTS);
    assert!(host.reg.get(MESSAGE_TOOL).is_none());
    let chat = Chat::live();
    let parked = Parked::new(RESULT);
    let (_run, run_token) = CancelToken::new();
    let (mut ctx, _events) = call_ctx(&host.reg, chat.id, &run_token, CALL_ID);
    ctx.provider = Arc::clone(&parked.provider);

    let reg = Arc::clone(&host.reg);
    let call = thread::spawn(move || {
        exec(
            &reg,
            TASK_TOOL,
            json!({ "description": NAME, "prompt": PROMPT }),
            &ctx,
        )
    });
    parked.wait_started();
    assert_eq!(
        request_move(&host.host.event_handle(), chat.id, CALL_ID),
        MoveOutcome::Moved
    );
    let result = call.join().expect("task call");
    assert!(result.backgrounded);
    assert!(done_text(&result).0.starts_with(MOVED_RECEIPT));

    parked.release.send(()).unwrap();
    assert_eq!(done_text(&host.task_done()), (RESULT.to_owned(), false));
}

/// The model sent its background tasks out in one batch, and the batch moved
/// as one call. The receipt lists each subagent's id. The batch's id reaches
/// all of them, a subagent's own id reaches just that one, and stopping one
/// leaves the rest and the batch running. Each result, early or in the final
/// reply, names the id the receipt gave it.
#[test]
fn the_tasks_of_a_moved_batch_are_reached_by_the_batchs_id_or_their_own() {
    let mut host = Host::task(Arc::new(ToolRegistry::new()));
    load_source_as_bundled(&host.host, BATCH_PLUGIN, BATCH, BundledLoad::default()).unwrap();
    let chat = Chat::live();
    let parked = Parked::new(RESULT);
    let (_run, run_token) = CancelToken::new();
    let (mut ctx, _events) = call_ctx(&host.reg, chat.id, &run_token, CALL_ID);
    ctx.provider = Arc::clone(&parked.provider);
    let tasks = [NAME, SECOND_NAME].map(|name| {
        json!({
            "tool": TASK_TOOL,
            "parameters": { "description": name, "prompt": PROMPT, "background": true },
        })
    });

    let result = exec(&host.reg, BATCH_TOOL, json!({ "tool_calls": tasks }), &ctx);

    assert!(result.backgrounded);
    let (receipt, _) = done_text(&result);
    let ids: Vec<&str> = receipt
        .lines()
        .filter_map(|line| line.strip_prefix(LISTED_TASK)?.split_once(')'))
        .map(|(id, _)| id)
        .collect();
    let [first, second] = ids[..] else {
        panic!("the receipt lists both tasks:\n{receipt}");
    };
    for _ in &tasks {
        parked.wait_started();
    }

    let (sent, failed) = message(&host, chat.id, CALL_ID, false);
    assert!(
        !failed && sent.contains(NAME) && sent.contains(SECOND_NAME),
        "{sent}"
    );
    let mut agent = chat.seed.tool_context(CancelToken::none());
    agent.mailbox = Some(chat.mailbox.clone());
    assert_eq!(
        done_text(&exec(&host.reg, STOP_TOOL, json!({ "id": second }), &agent)),
        (format!("{NESTED_STOPPED}{second}."), false)
    );
    assert_refused(&host, chat.id, second);
    let notices = poll_until("the stopped subagent never reported", || {
        Some(chat.mailbox.claim_wake()).filter(|notices| !notices.is_empty())
    });
    let [notice] = &notices[..] else {
        panic!("one part notice: {notices:?}");
    };
    let notice = notice.first_text_content().unwrap();
    assert!(
        notice.contains(second) && !notice.contains(CALL_ID),
        "the part is named by the id the receipt gave it: {notice}"
    );
    assert_eq!(
        message(&host, chat.id, first, false),
        (QUEUED.to_owned(), false)
    );

    // Dropping the release sender lets every turn finish, however many the
    // queued messages add.
    drop(parked);
    let (last, _) = done_text(&host.task_done());
    assert!(
        last.contains(&format!("{NAMED_SECTION}{first})")),
        "the last subagent's section names its id: {last}"
    );
}

/// Every envelope of the chat's stream up to the moved task's transcript,
/// which is the last thing it says there.
fn until_history(events: &mut UnboundedReceiver<Envelope>) -> Vec<Envelope> {
    let mut seen = Vec::new();
    loop {
        let envelope = wait_next(events, WAIT).expect("the task reports to the chat's stream");
        let last = matches!(
            &envelope.event,
            AgentEvent::SubagentHistory { tool_use_id, .. } if tool_use_id == CALL_ID
        );
        seen.push(envelope);
        if last {
            return seen;
        }
    }
}

/// What a headless driver gets of a moved task: its events stamped with
/// the call's id, as a foreground task's are, and never a `Done`, an `Error`
/// or a `StreamClosed`, which would read as the chat's own.
fn assert_reported_as_a_task(seen: &[Envelope]) {
    let stamped: Vec<_> = seen
        .iter()
        .filter_map(|envelope| envelope.subagent.as_ref())
        .collect();
    assert!(!stamped.is_empty(), "no subagent event reached the chat");
    assert!(
        stamped
            .iter()
            .all(|info| info.parent_tool_use_id == CALL_ID),
        "every event carries the task id"
    );
    assert!(
        !seen.iter().any(|envelope| matches!(
            envelope.event,
            AgentEvent::Done { .. } | AgentEvent::Error { .. } | AgentEvent::StreamClosed
        ) && envelope.subagent.is_some()),
        "a run end of the task reached the chat"
    );
}

#[test_case(true ; "started_in_the_background")]
#[test_case(false ; "moved_mid_run")]
fn a_headless_background_task_reports_to_its_chats_stream(background: bool) {
    let host = Host::headless_task(Arc::new(ToolRegistry::new()));
    let chat = Chat::live();
    let parked = Parked::new(RESULT);
    let (_run, run_token) = CancelToken::new();
    let (mut ctx, mut events) = call_ctx(&host.reg, chat.id, &run_token, CALL_ID);
    ctx.provider = Arc::clone(&parked.provider);

    let reg = Arc::clone(&host.reg);
    let input = json!({ "description": NAME, "prompt": PROMPT, "background": background });
    let call = thread::spawn(move || exec(&reg, TASK_TOOL, input, &ctx));
    parked.wait_started();
    if !background {
        assert_eq!(
            request_move(&host.host.event_handle(), chat.id, CALL_ID),
            MoveOutcome::Moved
        );
    }
    assert!(call.join().expect("task call").backgrounded);
    parked.release.send(()).unwrap();

    let seen = until_history(&mut events);
    assert_reported_as_a_task(&seen);
    let AgentEvent::SubagentHistory { messages, .. } = &seen.last().unwrap().event else {
        unreachable!()
    };
    assert!(
        messages
            .iter()
            .any(|message| message.first_text_content() == Some(RESULT)),
        "the transcript holds the answer"
    );
}

/// The control a headless driver took from the task's events stops it. Its
/// first turn calls a tool, so it has spoken before it parks on the second.
#[test]
fn a_headless_background_task_stops_through_its_reported_control() {
    let host = Host::headless_task(Arc::new(ToolRegistry::new()));
    let chat = Chat::live();
    let parked = Parked::with_first_turn(
        RESULT,
        Some(ContentBlock::tool_use(
            GUARDED_CALL_ID,
            GUARDED_TOOL,
            json!({ "target": "x" }),
        )),
    );
    let (_run, run_token) = CancelToken::new();
    let (mut ctx, mut events) = call_ctx(&host.reg, chat.id, &run_token, CALL_ID);
    ctx.provider = Arc::clone(&parked.provider);

    assert!(exec(&host.reg, TASK_TOOL, task_input(), &ctx).backgrounded);
    parked.wait_started();
    parked.release.send(()).unwrap();
    parked.wait_started();
    let control = loop {
        let envelope = wait_next(&mut events, WAIT).expect("the task reports to the chat's stream");
        if let Some(info) = envelope.subagent {
            break info.control;
        }
    };
    control.end(EndReason::Stopped(Cutter::User));

    assert_reported_as_a_task(&until_history(&mut events));
    assert!(control.ended().is_some());
}

/// With no tab to ask in, a moved task's prompt goes to the chat's stream,
/// like a foreground task's, for a driver that answers prompts (ACP, the
/// SDK) to answer on the task's own channel. A driver that cannot answer
/// (`-p`) never sees it, and the prompt is denied as before.
#[test_case(true ; "a_driver_that_answers_is_asked")]
#[test_case(false ; "a_driver_that_cannot_answer_is_not")]
fn a_headless_background_task_asks_on_its_chats_stream(answerable: bool) {
    let reg = Arc::clone(ToolRegistry::global_arc());
    let host = Host::headless_task(Arc::clone(&reg));
    host.host.load_source(GUARDED_PLUGIN, GUARDED_SRC).unwrap();
    let chat = Chat::live();
    let project = TempDir::new().unwrap();
    let (_run, run_token) = CancelToken::new();
    let (mut ctx, mut events) = call_ctx(&reg, chat.id, &run_token, CALL_ID);
    ctx.provider = Parked::with_first_turn(
        RESULT,
        Some(ContentBlock::tool_use(
            GUARDED_CALL_ID,
            GUARDED_TOOL,
            json!({ "target": "x" }),
        )),
    )
    .provider;
    ctx.permissions = Arc::new(PermissionManager::new(
        PermissionsConfig::default(),
        project.path().to_owned(),
        ProjectConfig::discover(project.path()),
        Arc::default(),
    ));
    let (_answer_tx, answer_rx) = unbounded_channel::<String>();
    if answerable {
        ctx.user_response_rx = Some(Arc::new(AsyncMutex::new(answer_rx)));
    }

    assert!(exec(&reg, TASK_TOOL, task_input(), &ctx).backgrounded);

    if !answerable {
        let seen = until_history(&mut events);
        assert!(
            !seen
                .iter()
                .any(|envelope| matches!(envelope.event, AgentEvent::PermissionRequest { .. })),
            "nobody could answer the prompt"
        );
        return;
    }

    let asked = loop {
        let envelope = wait_next(&mut events, WAIT).expect("the task asks on the chat's stream");
        if let AgentEvent::PermissionRequest { .. } = envelope.event {
            break envelope.subagent;
        }
    };
    let info = asked.expect("the ask names its task");
    assert_eq!(info.parent_tool_use_id, CALL_ID);
    assert!(info.answer_tx.is_some(), "the driver can answer it");
    host.host
        .event_handle()
        .cancel_plugin_session(chat.id, CALL_ID);
}
