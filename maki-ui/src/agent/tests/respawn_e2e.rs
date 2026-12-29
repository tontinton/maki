//! Work that outlives the runtime it started on: a respawn hands the tab a
//! fresh runtime, while a call the old one moved to the background still
//! runs and still has to reach the tab.

use std::sync::Arc;

use arc_swap::ArcSwap;
use maki_agent::{AgentEvent, ModelSlot};
use maki_lua::MoveOutcome;
use maki_lua::test_support::wait_reply;
use serde_json::json;

use crate::app::tests::test_app;
use crate::components::test_model;

use super::harness::{Step, WAIT, World, answer, call};
use super::{StubProvider, respawn};

const PLUGIN: &str = "respawn_e2e";
const PARK_TOOL: &str = "rsp_park";
const PARK_ID: &str = "toolu_rsp_park";
const FIRST_RUN: u64 = 1;
const BUILD_PROMPT: &str = "run the build";
const WAITING_TEXT: &str = "the build runs in the background";
const NO_OUTCOME: &str = "the move request was never answered";

/// `rsp_park` stands in for a long command that reports its pieces as it
/// goes: it can move, and a click on its buffer reports a part and ends it.
const PLUGIN_SRC: &str = r#"
maki.api.register_tool({
  name = "rsp_park",
  description = "reports a part on a click and can move to the background",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  handler = function(_, ctx)
    local buf = maki.ui.buf()
    buf:on("click", function()
      ctx:set_parts({ { id = "rsp_part", name = "build", tool = "bash", status = "working" } })
      ctx:finish("done")
    end)
    ctx:live_buf(buf)
    ctx:on_background(function()
      return "Running in the background"
    end)
    maki.fn.jobstart("sleep 600", {})
    return nil
  end,
})
"#;

/// The tab's stream outlives each runtime, so what a moved call says after
/// a respawn still reaches the tab, through the host that serves it now.
#[test]
fn a_moved_call_keeps_reaching_the_tab_after_a_respawn() {
    let mut world = World::start(
        PLUGIN,
        PLUGIN_SRC,
        vec![
            Step::new(call(PARK_ID, PARK_TOOL, json!({}))),
            Step::new(answer(WAITING_TEXT)),
        ],
    );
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
    world.wait_idle();

    let model_slot = Arc::new(ArcSwap::from_pointee(ModelSlot {
        model: test_model(),
        provider: Arc::new(StubProvider::default()),
    }));
    respawn(&mut world.handles, &model_slot, &mut test_app());
    world
        .host
        .event_handle()
        .request_click(world.chat(), PARK_ID.to_owned(), 0);

    world.wait_for(|event| matches!(event, AgentEvent::ToolParts { id, .. } if id == PARK_ID));
}
