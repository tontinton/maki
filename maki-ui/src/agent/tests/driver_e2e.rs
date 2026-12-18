//! The TUI's agent driver seen from outside: what Esc, steering, the queue,
//! opening another session and quitting do to the runs a tab's loop serves.
//! Each scenario checks what the model reads, what the tab shows and what
//! the session file keeps, so it holds for whatever drives the loop.

use maki_agent::{AgentEvent, DoneReason, RunOrigin};
use maki_providers::{ContentBlock, Message, Role, StreamResponse};
use serde_json::json;
use test_case::test_case;
use tokio::sync::mpsc::unbounded_channel;

use crate::AppSession;
use crate::components::test_model;

use super::harness::{GATE_CLOSED, SeenRequest, Step, World, answer, assert_append_only, call};

const PLUGIN: &str = "driver_e2e";
const HANG_TOOL: &str = "drv_hang";
const HANG_ID: &str = "toolu_hang";
/// The id a restored queue and a prompt typed while maki wakes up both carry,
/// before the tab starts a run of its own.
const EARLIEST_RUN: u64 = 0;
const FIRST_RUN: u64 = 1;
/// A run the tab started while the loop was still on the first one.
const NEWER_RUN: u64 = 2;
/// Esc, or a fresh loop under the tab, moves the tab past the run it left,
/// and the next prompt starts one more.
const AFTER_ESC: u64 = FIRST_RUN + 2;
const FIRST_PROMPT: &str = "run the build";
const FIRST_ANSWER: &str = "the build started";
const PARTIAL_REPLY: &str = "the build is half";
const PARTIAL_OUTPUT: &str = "compiled 3 of 7 crates";
const NEXT_PROMPT: &str = "did it pass?";
const NEXT_ANSWER: &str = "it passed";
const STALE_TYPED: &str = "and then deploy";
const BURST: [&str; 3] = ["also run clippy", "skip the docs", "then report back"];
const DRAFT: &str = "then tag the release";
const LOADED_PROMPT: &str = "what changed since yesterday?";
const LOADED_ANSWER: &str = "two crates moved";
const LOADED_CWD: &str = "/tmp";
const KEPT_PARTIAL: &str = "the model never read the reply the user saw before Esc";
const CALL_UNANSWERED: &str = "the cancelled call has no result, so the request would be refused";
const QUEUE_REVIVED: &str =
    "the session file would bring back messages the loop already took or dropped";
const DRAFT_LOST: &str = "the session file lost what the user left in the input box";
const RAN_AFTER_TEARDOWN: &str = "work reached the model after its loop was torn down";

/// `drv_hang` stands in for a long command that only Esc ends. Like bash it
/// returns at once and keeps a job, so a cancel finishes it without waiting
/// out the abandon window a parked handler would. Its move hook is there for
/// the event it sends: once that is out, the handler is running.
const PLUGIN_SRC: &str = r#"
maki.api.register_tool({
  name = "drv_hang",
  description = "runs until its run is cancelled",
  schema = {
    type = "object",
    properties = { partial = { type = "string" } },
  },
  audiences = { "main" },
  handler = function(input, ctx)
    maki.async.on_cancel(function()
      ctx:finish({ llm_output = input.partial })
    end)
    maki.fn.jobstart("sleep 600", {})
    ctx:on_background(function()
      return input.partial
    end)
    return nil
  end,
})
"#;

fn hang_call() -> StreamResponse {
    call(HANG_ID, HANG_TOOL, json!({ "partial": PARTIAL_OUTPUT }))
}

fn start(steps: Vec<Step>) -> World {
    World::start(PLUGIN, PLUGIN_SRC, steps)
}

fn prompted(origin_run: u64, text: &str) -> RunOrigin {
    RunOrigin::Prompt {
        input: origin_run,
        text: text.into(),
    }
}

/// A session saved earlier, one finished turn long.
fn earlier_session() -> AppSession {
    let mut session = AppSession::new(&test_model().spec(), LOADED_CWD);
    session.push_message(Message::user(LOADED_PROMPT.into()));
    session.push_message(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::Text {
            text: LOADED_ANSWER.into(),
        }],
        ..Default::default()
    });
    session
}

/// What every Esc ends with: the loop outlives the run it cancelled, the tab
/// shows the next run but never the end of the cancelled one, and the next
/// prompt reaches the model on top of what that run left behind.
#[track_caller]
fn serve_after_esc(world: &mut World, cancelled: &SeenRequest) -> SeenRequest {
    world.wait_idle();
    world.prompt(AFTER_ESC, NEXT_PROMPT);
    let next = world.next_request();
    world.wait_idle();

    assert_append_only(cancelled, &next);
    assert_eq!(next.prompts().last(), Some(&NEXT_PROMPT));
    assert_eq!(
        world.done_reasons(),
        [DoneReason::Cancelled, DoneReason::EndTurn]
    );
    assert_eq!(world.shown_done_reasons(), [DoneReason::EndTurn]);
    world.assert_settled();
    next
}

#[test]
fn esc_while_streaming_keeps_the_partial_reply_and_the_next_prompt_runs() {
    let mut world = start(vec![
        Step::stuck().streaming(PARTIAL_REPLY),
        Step::new(answer(NEXT_ANSWER)),
    ]);
    world.prompt(FIRST_RUN, FIRST_PROMPT);
    let cancelled = world.next_request();
    world
        .wait_for(|event| matches!(event, AgentEvent::TextDelta { text } if text == PARTIAL_REPLY));
    world.cancel(FIRST_RUN);

    let next = serve_after_esc(&mut world, &cancelled);
    assert_eq!(next.prompts(), [FIRST_PROMPT, NEXT_PROMPT]);
    assert!(
        next.messages
            .iter()
            .any(|message| message.role == Role::Assistant
                && message
                    .first_text_content()
                    .is_some_and(|text| text.starts_with(PARTIAL_REPLY))),
        "{KEPT_PARTIAL}"
    );
    world.quit().assert_saved(&next, NEXT_ANSWER);
}

#[test]
fn esc_during_a_tool_call_answers_the_call_and_the_next_prompt_runs() {
    let mut world = start(vec![Step::new(hang_call()), Step::new(answer(NEXT_ANSWER))]);
    world.prompt(FIRST_RUN, FIRST_PROMPT);
    let cancelled = world.next_request();
    world.wait_movable(HANG_ID);
    world.cancel(FIRST_RUN);

    let next = serve_after_esc(&mut world, &cancelled);
    assert!(next.tool_result(HANG_ID).is_some(), "{CALL_UNANSWERED}");
    world.quit().assert_saved(&next, NEXT_ANSWER);
}

/// Esc drops what was queued under the cancelled run, so the loop never runs
/// it and a resume does not bring it back. Newer work stays, and what waited
/// behind the cancelled run goes out as one run and one request.
#[test]
fn esc_drops_work_queued_under_its_run_and_batches_newer_work() {
    let mut world = start(vec![Step::stuck(), Step::new(answer(NEXT_ANSWER))]);
    world.prompt(FIRST_RUN, FIRST_PROMPT);
    let cancelled = world.next_request();
    world.queue_typed(FIRST_RUN, STALE_TYPED);
    for text in BURST {
        world.queue_typed(NEWER_RUN, text);
    }
    world.cancel(FIRST_RUN);
    let batch = world.next_request();
    world.wait_idle();

    assert_append_only(&cancelled, &batch);
    assert_eq!(
        batch.prompts(),
        [FIRST_PROMPT, BURST[0], BURST[1], BURST[2]]
    );
    assert_eq!(world.consumed(), BURST);
    assert_eq!(
        world.origins(),
        [
            prompted(FIRST_RUN, FIRST_PROMPT),
            prompted(NEWER_RUN, BURST[2]),
        ]
    );
    assert_eq!(
        world.done_reasons(),
        [DoneReason::Cancelled, DoneReason::EndTurn]
    );
    assert_eq!(world.shown_done_reasons(), [DoneReason::EndTurn]);
    world.assert_settled();
    let quit = world.quit();
    quit.assert_saved(&batch, NEXT_ANSWER);
    assert!(
        quit.saved.meta.queued_messages.is_empty(),
        "{QUEUE_REVIVED}"
    );
}

/// Esc can beat the loop to a prompt the tab already queued, and Esc is a
/// watermark: one arriving late for an older run never lets the beaten prompt
/// back in. The loop never starts it, so the model never reads it.
#[test_case(&[FIRST_RUN], FIRST_RUN ; "esc_on_its_run")]
#[test_case(&[NEWER_RUN, FIRST_RUN], NEWER_RUN ; "a_late_esc_on_an_older_run_lets_nothing_back_in")]
fn a_prompt_esc_beat_to_the_loop_never_runs(escs: &[u64], beaten_run: u64) {
    let mut world = start(vec![Step::new(answer(NEXT_ANSWER))]);
    for &run_id in escs {
        world.cancel(run_id);
    }
    world.prompt(beaten_run, FIRST_PROMPT);
    world.prompt(AFTER_ESC, NEXT_PROMPT);
    let only = world.next_request();
    world.wait_idle();

    assert_eq!(only.prompts(), [NEXT_PROMPT]);
    assert_eq!(world.origins(), [prompted(AFTER_ESC, NEXT_PROMPT)]);
    assert_eq!(world.done_reasons(), [DoneReason::EndTurn]);
    assert_eq!(world.shown_done_reasons(), [DoneReason::EndTurn]);
    world.assert_settled();
    world.quit().assert_saved(&only, NEXT_ANSWER);
}

/// An Esc can reach the loop after the run it was pressed on ended and the
/// next one started. It must not touch the run the user is watching now.
#[test_case(FIRST_RUN ; "esc_on_the_run_that_just_ended")]
#[test_case(EARLIEST_RUN ; "esc_on_a_run_before_it")]
fn a_late_esc_leaves_the_live_run_alone(late_esc: u64) {
    let (release_model, model_gate) = unbounded_channel::<()>();
    let mut world = start(vec![
        Step::new(answer(FIRST_ANSWER)),
        Step::new(answer(NEXT_ANSWER)).held(model_gate),
    ]);
    world.prompt(FIRST_RUN, FIRST_PROMPT);
    let first = world.next_request();
    world.wait_idle();
    world.prompt(NEWER_RUN, NEXT_PROMPT);
    let live = world.next_request();
    world.cancel(late_esc);
    release_model.send(()).expect(GATE_CLOSED);
    world.wait_idle();

    assert_append_only(&first, &live);
    assert_eq!(live.prompts(), [FIRST_PROMPT, NEXT_PROMPT]);
    assert_eq!(
        world.shown_done_reasons(),
        [DoneReason::EndTurn, DoneReason::EndTurn]
    );
    assert_eq!(world.done_reasons(), world.shown_done_reasons());
    world.assert_settled();
    world.quit().assert_saved(&live, NEXT_ANSWER);
}

/// What the user types while the model works lands at the next turn boundary
/// of the same run, all of it in one request, instead of waiting for a run of
/// its own. A quit after that saves nothing as still queued, and keeps the
/// draft the user left in the box.
#[test]
fn messages_typed_mid_run_steer_it_in_one_request() {
    let (release_model, model_gate) = unbounded_channel::<()>();
    let mut world = start(vec![
        Step::new(answer(FIRST_ANSWER)).held(model_gate),
        Step::new(answer(NEXT_ANSWER)),
    ]);
    world.prompt(FIRST_RUN, FIRST_PROMPT);
    let first = world.next_request();
    for text in BURST {
        world.queue_typed(FIRST_RUN, text);
    }
    world.type_draft(DRAFT);
    release_model.send(()).expect(GATE_CLOSED);
    let steered = world.next_request();
    world.wait_idle();

    assert_append_only(&first, &steered);
    assert_eq!(
        steered.prompts(),
        [FIRST_PROMPT, BURST[0], BURST[1], BURST[2]]
    );
    assert_eq!(world.consumed(), BURST);
    assert_eq!(world.origins(), [prompted(FIRST_RUN, FIRST_PROMPT)]);
    assert_eq!(world.done_reasons(), [DoneReason::EndTurn]);
    world.assert_settled();
    let quit = world.quit();
    quit.assert_saved(&steered, NEXT_ANSWER);
    assert!(
        quit.saved.meta.queued_messages.is_empty(),
        "{QUEUE_REVIVED}"
    );
    assert_eq!(
        quit.saved.meta.input_draft.as_deref(),
        Some(DRAFT),
        "{DRAFT_LOST}"
    );
}

/// Opening another session mid-run hands the tab to a fresh loop. The run
/// the old loop was on ends unseen, and the next prompt reaches the model on
/// the opened session's transcript, which is what the file then keeps.
#[test]
fn opening_a_session_mid_run_serves_it_on_a_fresh_loop() {
    let mut world = start(vec![Step::stuck(), Step::new(answer(NEXT_ANSWER))]);
    world.prompt(FIRST_RUN, FIRST_PROMPT);
    let _abandoned = world.next_request();
    world.open_session(earlier_session());
    world.prompt(AFTER_ESC, NEXT_PROMPT);
    let next = world.next_request();
    // The old loop may still report its own end and `QueueDrained` after
    // this. Only an `EndTurn` belongs to the new run.
    world.wait_for(|event| {
        matches!(
            event,
            AgentEvent::Done {
                reason: DoneReason::EndTurn,
                ..
            }
        )
    });
    world.wait_idle();

    assert_eq!(next.prompts(), [LOADED_PROMPT, NEXT_PROMPT]);
    assert_eq!(
        world.origins(),
        [
            prompted(FIRST_RUN, FIRST_PROMPT),
            prompted(AFTER_ESC, NEXT_PROMPT),
        ]
    );
    assert_eq!(world.shown_done_reasons(), [DoneReason::EndTurn]);
    world.assert_settled();
    world.quit().assert_saved(&next, NEXT_ANSWER);
}

/// Teardown ends the run in flight and the loop with it, without waiting out
/// the call it was in. Nothing reaches the model after it, not even a prompt
/// that raced it.
#[test]
fn a_torn_down_loop_ends_and_starts_nothing_else() {
    let mut world = start(vec![Step::new(hang_call())]);
    world.prompt(FIRST_RUN, FIRST_PROMPT);
    let _ = world.next_request();
    world.wait_movable(HANG_ID);
    world.handles.cancel_all();
    world.prompt(AFTER_ESC, NEXT_PROMPT);

    assert_eq!(world.quit().untaken_requests, 0, "{RAN_AFTER_TEARDOWN}");
}
