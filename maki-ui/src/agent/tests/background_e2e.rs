//! Moving a running call to the background through a real agent loop: a
//! scripted model, the bundled `task_stop`, and a Lua tool that registers a
//! move hook. Each scenario follows the move from the Ctrl+B request to what
//! the model reads and what the transcript shows.

use std::iter;
use std::time::Instant;

use maki_agent::{AgentEvent, DoneReason, ToolDoneEvent};
use maki_lua::test_support::{wait_next, wait_reply};
use maki_lua::{MoveOutcome, UiAction};
use maki_providers::{ContentBlock, Message};
use serde_json::json;
use tokio::sync::mpsc::unbounded_channel;

use super::harness::{
    Fact, GATE_CLOSED, SeenRequest, Step, WAIT, World, answer, assert_append_only, call,
};

const PLUGIN: &str = "background_e2e";
const PARK_TOOL: &str = "bg_park";
const NOOP_TOOL: &str = "bg_noop";
const STOP_TOOL: &str = "task_stop";
const PARK_ID: &str = "toolu_park";
const NOOP_ID: &str = "toolu_noop";
const STOP_ID: &str = "toolu_stop";
const FIRST_RUN: u64 = 1;
const SECOND_RUN: u64 = 2;
const BUILD_PROMPT: &str = "run the build";
const NEXT_PROMPT: &str = "what happened to the build?";
const WAITING_TEXT: &str = "the build runs in the background";
const PASSED_TEXT: &str = "the build passed";
const RECEIPT: &str = "Running in the background";
const SUMMARY: &str = "build tests";
const FINAL_OUTPUT: &str = "all tests passed";
const PARTIAL_OUTPUT: &str = "partial output so far";
const NOOP_OUTPUT: &str = "noop done";
/// What the parker's handler ends with when nothing cancelled it.
const FINAL_REPLY: &str = "all tests passed:false";
const NO_OUTCOME: &str = "the move request was never answered";
const NO_TASK_EVENT: &str = "the moved call never delivered its final reply";
const ROW_MISSING: &str = "the call never finished its row";
const RECEIPT_MISSING: &str = "the model's next request carries no result for the moved call";
const NO_NOTICE: &str = "the finished task never reached the model";
const NO_STOP_RESULT: &str = "the model got no answer to task_stop";
const NOTICE_MISPLACED: &str = "the notice follows the tool results of the round";

// Mirrors of the wording in maki-lua's runtime and registry.
const MOVED_BY_USER: &str = "Moved to the background by the user";
const FINISHED: &str = "finished";
const CANCELLED: &str = "cancelled";

/// `bg_park` stands in for a long command: it can move, and it ends when the
/// test clicks its buffer. Like bash it returns at once and keeps a job, so a
/// cancel finishes it with partial output without waiting out the abandon
/// window a parked handler would.
const PLUGIN_SRC: &str = r#"
maki.api.register_tool({
  name = "bg_park",
  description = "waits for a click and can move to the background",
  schema = {
    type = "object",
    properties = {
      receipt = { type = "string" },
      final = { type = "string" },
      partial = { type = "string" },
      summary = { type = "string" },
    },
  },
  audiences = { "main" },
  header = function(input)
    return input.summary
  end,
  handler = function(input, ctx)
    local buf = maki.ui.buf()
    buf:on("click", function()
      ctx:finish(input.final .. ":" .. tostring(ctx:cancelled()))
    end)
    ctx:live_buf(buf)
    ctx:on_background(function()
      return input.receipt
    end)
    maki.async.on_cancel(function()
      ctx:finish({ llm_output = input.partial })
    end)
    maki.fn.jobstart("sleep 600", {})
    return nil
  end,
})

maki.api.register_tool({
  name = "bg_noop",
  description = "returns at once",
  schema = {
    type = "object",
    properties = { output = { type = "string" } },
  },
  audiences = { "main" },
  handler = function(input)
    return input.output
  end,
})
"#;

fn holds_tool_result(message: &Message, id: &str) -> bool {
    message.content.iter().any(
        |block| matches!(block, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == id),
    )
}

/// The notice the model reads when {output} ended the task.
fn expected_text(output: &str) -> String {
    format!("Background {PARK_TOOL} {PARK_ID} ({SUMMARY}) {FINISHED}:\n\n{output}")
}

/// The model's view of a move: the receipt answers the call, names the task
/// and says how to stop it.
#[track_caller]
fn assert_receipt(request: &SeenRequest) {
    let (receipt, is_error) = request.tool_result(PARK_ID).expect(RECEIPT_MISSING);
    assert!(!is_error, "{receipt}");
    for fragment in [RECEIPT, MOVED_BY_USER, PARK_ID, STOP_TOOL] {
        assert!(
            receipt.contains(fragment),
            "{fragment} missing from {receipt}"
        );
    }
}

/// A run whose first call is `bg_park`, moved to the background by Ctrl+B,
/// then answered with {steps}. Returns the request that carries the receipt.
fn moved(steps: Vec<Step>) -> (World, SeenRequest) {
    let park = call(
        PARK_ID,
        PARK_TOOL,
        json!({
            "receipt": RECEIPT,
            "final": FINAL_OUTPUT,
            "partial": PARTIAL_OUTPUT,
            "summary": SUMMARY,
        }),
    );
    let steps = iter::once(Step::new(park)).chain(steps).collect();
    let mut world = World::start(PLUGIN, PLUGIN_SRC, steps);
    world.prompt(FIRST_RUN, BUILD_PROMPT);
    world.wait_movable(PARK_ID);
    let outcome = world
        .host
        .event_handle()
        .request_background_in(world.chat(), PARK_ID.to_owned());
    assert_eq!(
        wait_reply(outcome, WAIT).expect(NO_OUTCOME),
        MoveOutcome::Moved
    );
    let first = world.next_request();
    let receipt = world.next_request();
    assert_append_only(&first, &receipt);
    assert_receipt(&receipt);
    (world, receipt)
}

impl World {
    fn finish_moved_call(&self) {
        self.host
            .event_handle()
            .request_click(self.chat(), PARK_ID.to_owned(), 0);
    }

    /// The final reply of the moved call, as its task tab gets it. The chat
    /// was told before this is sent.
    fn task_done(&mut self) -> ToolDoneEvent {
        let deadline = Instant::now() + WAIT;
        loop {
            let action = wait_next(
                &mut self.ui,
                deadline.saturating_duration_since(Instant::now()),
            )
            .expect(NO_TASK_EVENT);
            if let UiAction::PluginTaskEvent { envelope, .. } = action
                && let AgentEvent::ToolDone(done) = envelope.event
            {
                return *done;
            }
        }
    }

    fn observation_lines(&self) -> Vec<(&str, Option<&str>)> {
        self.facts()
            .filter_map(|fact| match fact {
                Fact::ObservationLine { text, detail } => Some((text.as_str(), detail.as_deref())),
                _ => None,
            })
            .collect()
    }

    /// The transcript row of the moved call carries the receipt and knows it
    /// moved. Only events already read count, so call it after `wait_idle`.
    #[track_caller]
    fn assert_row_moved(&self) {
        let backgrounded = self
            .facts()
            .find_map(|fact| match fact {
                Fact::ToolDone { id, backgrounded } if id == PARK_ID => Some(*backgrounded),
                _ => None,
            })
            .expect(ROW_MISSING);
        assert!(backgrounded);
    }

    /// The task that ended with {output} reached the model in {request} as one
    /// notice, and the transcript as one line that reads {outcome}.
    #[track_caller]
    fn assert_notice(&self, request: &SeenRequest, output: &str, outcome: &str) {
        let display = format!("Background {PARK_TOOL} {outcome}: {SUMMARY}");
        let observations = request.observations();
        let [notice] = observations[..] else {
            panic!("{NO_NOTICE}: {observations:?}");
        };
        assert_eq!(
            notice.first_text_content(),
            Some(expected_text(output).as_str())
        );
        assert_eq!(notice.display_text.as_deref(), Some(display.as_str()));
        assert_eq!(self.observation_lines(), [(display.as_str(), Some(output))]);
    }

    #[track_caller]
    fn assert_no_wake_left(&self) {
        assert!(!self.handles.mailbox().claim_wake());
    }
}

#[test]
fn a_moved_call_whose_turn_ends_wakes_the_chat_with_its_result() {
    let (mut world, receipt) = moved(vec![
        Step::new(answer(WAITING_TEXT)),
        Step::new(answer(PASSED_TEXT)),
    ]);
    world.wait_idle();
    world.assert_row_moved();
    world.assert_no_wake_left();
    world.let_wakes();

    // The loop may sit in `$EDITOR` from here on.
    world.finish_moved_call();
    assert_eq!(world.task_done().output.as_text(), FINAL_REPLY);
    let woken = world.next_request();
    world.wait_idle();

    assert_append_only(&receipt, &woken);
    world.assert_notice(&woken, FINAL_REPLY, FINISHED);
    assert_eq!(
        world.done_reasons(),
        [DoneReason::EndTurn, DoneReason::EndTurn]
    );
    world.assert_settled();
}

#[test]
fn a_result_landing_mid_run_follows_the_next_tool_results_without_a_new_request() {
    let (release_model, model_gate) = unbounded_channel::<()>();
    let (mut world, receipt) = moved(vec![
        Step::new(call(NOOP_ID, NOOP_TOOL, json!({ "output": NOOP_OUTPUT }))).held(model_gate),
        Step::new(answer(PASSED_TEXT)),
    ]);
    world.finish_moved_call();
    assert_eq!(world.task_done().output.as_text(), FINAL_REPLY);
    release_model.send(()).expect(GATE_CLOSED);
    let after_results = world.next_request();
    world.wait_idle();
    world.assert_row_moved();

    assert_append_only(&receipt, &after_results);
    world.assert_notice(&after_results, FINAL_REPLY, FINISHED);
    let notice_at = after_results
        .messages
        .iter()
        .position(Message::is_observation)
        .expect(NO_NOTICE);
    assert!(
        holds_tool_result(&after_results.messages[notice_at - 1], NOOP_ID),
        "{NOTICE_MISPLACED}"
    );
    assert_eq!(world.done_reasons(), [DoneReason::EndTurn]);
    world.assert_settled();
    world.assert_no_wake_left();
}

#[test]
fn a_task_stopped_by_the_user_is_a_quiet_notice_that_waits_for_the_next_prompt() {
    let (mut world, receipt) = moved(vec![
        Step::new(answer(WAITING_TEXT)),
        Step::new(answer(PASSED_TEXT)),
    ]);
    world.wait_idle();
    world.assert_row_moved();

    world.host.event_handle().stop_task(world.chat(), PARK_ID);
    assert_eq!(world.task_done().output.as_text(), PARTIAL_OUTPUT);
    world.assert_no_wake_left();

    world.prompt(SECOND_RUN, NEXT_PROMPT);
    let next = world.next_request();
    world.wait_idle();

    assert_append_only(&receipt, &next);
    world.assert_notice(&next, PARTIAL_OUTPUT, CANCELLED);
    world.assert_settled();
}

#[test]
fn a_task_stop_by_the_model_returns_the_partial_output_and_sends_no_notice() {
    let (mut world, receipt) = moved(vec![
        Step::new(call(STOP_ID, STOP_TOOL, json!({ "id": PARK_ID }))),
        Step::new(answer(PASSED_TEXT)),
    ]);
    let after_stop = world.next_request();
    world.wait_idle();
    world.assert_row_moved();

    let (stopped, is_error) = after_stop.tool_result(STOP_ID).expect(NO_STOP_RESULT);
    assert!(!is_error, "{stopped}");
    assert!(stopped.contains(PARTIAL_OUTPUT), "{stopped}");
    assert_eq!(world.task_done().output.as_text(), PARTIAL_OUTPUT);

    assert_append_only(&receipt, &after_stop);
    assert!(after_stop.observations().is_empty());
    assert!(world.observation_lines().is_empty());
    assert!(world.handles.mailbox().drain().is_empty());
    assert_eq!(world.done_reasons(), [DoneReason::EndTurn]);
    world.assert_settled();
}

/// Esc does not touch moved work, which keeps running and reports like any
/// other. The host holds the wake, as the tab has yet to say that it need not.
#[test]
fn esc_leaves_moved_work_running() {
    let (mut world, _) = moved(vec![Step::stuck()]);
    world.cancel(FIRST_RUN);
    world.wait_idle();
    world.assert_row_moved();
    assert_eq!(world.done_reasons(), [DoneReason::Cancelled]);
    world.assert_no_wake_left();

    world.finish_moved_call();
    assert_eq!(world.task_done().output.as_text(), FINAL_REPLY);
    assert!(world.handles.mailbox().claim_wake());
    let wake = world.handles.mailbox().drain();
    let [notice] = &wake[..] else {
        panic!("{NO_NOTICE}: {wake:?}");
    };
    assert_eq!(
        notice.first_text_content(),
        Some(expected_text(FINAL_REPLY).as_str())
    );
    world.assert_settled();
}

/// A quit while a moved call still runs keeps its receipt and lists it as
/// pending, so the resumed session tells the model the task was lost instead
/// of leaving it waiting.
#[test]
fn a_quit_while_moved_work_runs_saves_it_as_pending() {
    let (mut world, receipt) = moved(vec![Step::new(answer(WAITING_TEXT))]);
    world.wait_idle();
    world.assert_settled();

    let quit = world.quit();
    quit.assert_saved(&receipt, WAITING_TEXT);
    assert_eq!(quit.saved.meta.pending_background, [PARK_ID]);
}
