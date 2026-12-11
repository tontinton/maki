use std::sync::Arc;
use std::time::Duration;

use maki_agent::agent::{
    AgentCall, AgentSlot, CompactAnswer, CompactJob, CompactReason, CompactResult, SummaryCall,
    SummaryDoor, SummaryInputs,
};
use maki_agent::cancel::CancelToken;
use maki_agent::tools::ToolRegistry;
use maki_lua::PluginHost;
use maki_lua::test_support::runtime;
use maki_providers::{ContentBlock, Message, Role};
use test_case::test_case;
use tokio::join;
use tokio::time::timeout;

const PLUGIN: &str = "compaction";
const QUESTION: &str = "What did we do so far?";
const SUMMARY: &str = "We fixed the parser.";
const INSTRUCTIONS: &str = "Keep the error codes.";
const TRANSCRIPT_TEXT: &str = "Fix the parser.";
const MODEL: &str = "anthropic/claude-haiku-4-5";
const CONTEXT_WINDOW: u32 = 200_000;
const USABLE: u32 = 180_000;
/// Only reached when something is stuck, so a slow machine never trips it.
const TIMEOUT: Duration = Duration::from_secs(30);
const USER_PLUGIN: &str = "user_compaction";
const USER_SYSTEM: &str = "user system";
const USER_PROMPT: &str = "user prompt";
const NEVER_ANSWERED: &str = "the compaction chain never answered";
const DOOR_UNOPENED: &str = "the chain never asked for the summary";

fn text(role: Role, body: &str) -> Message {
    Message {
        role,
        content: vec![ContentBlock::Text {
            text: body.to_owned(),
        }],
        ..Default::default()
    }
}

fn served() -> CompactResult {
    CompactResult {
        messages: vec![text(Role::User, QUESTION), text(Role::Assistant, SUMMARY)],
        summary: SUMMARY.to_owned(),
        resume: None,
    }
}

/// Fires `agent.compact` over the real built-ins and serves the summary the
/// way the agent does, returning the chain's answer and what it asked for.
/// `user_plugin` loads after the built-ins, so its layer is outer.
fn compact(
    instructions: Option<&str>,
    user_plugin: Option<&str>,
) -> (Option<CompactAnswer>, SummaryInputs) {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::with_all_builtins(Arc::clone(&reg)).unwrap();
    if let Some(source) = user_plugin {
        host.load_source(USER_PLUGIN, source).unwrap();
    }
    let hook = reg
        .agent_hook()
        .expect("the plugin host installs one at boot");
    assert!(hook.wraps(AgentSlot::Compact));

    let (door, calls) = SummaryDoor::new();
    let req = CompactJob {
        reason: CompactReason::Manual,
        instructions: instructions.map(str::to_owned),
        model: MODEL.to_owned(),
        usable: USABLE,
        window: CONTEXT_WINDOW,
        transcript: Arc::new(vec![text(Role::User, TRANSCRIPT_TEXT)]),
        summarized: 1,
        previous: 0,
        door,
    };
    let cancel = CancelToken::none();
    let call = AgentCall {
        session_id: None,
        task_id: None,
        model: MODEL,
        context_size: 0,
        context_window: CONTEXT_WINDOW,
        cancel: &cancel,
    };
    let serve = async {
        let SummaryCall { inputs, reply } = calls.await.expect(DOOR_UNOPENED);
        reply
            .send(Ok(served()))
            .expect("the chain awaits the summary");
        inputs
    };
    runtime()
        .block_on(async {
            timeout(TIMEOUT, async { join!(hook.compact(req, &call), serve) }).await
        })
        .expect(NEVER_ANSWERED)
}

/// Maki appends the instructions itself, so the plugin passes them through.
#[test_case(None ; "no_instructions")]
#[test_case(Some(INSTRUCTIONS) ; "with_instructions")]
fn the_plugin_writes_the_prompts_and_keeps_the_summary(instructions: Option<&str>) {
    let (answer, inputs) = compact(instructions, None);

    assert!(
        inputs
            .system
            .is_some_and(|system| !system.trim().is_empty())
    );
    let prompt = inputs.prompt.expect("the plugin sets the prompt");
    assert!(!prompt.contains(INSTRUCTIONS));
    assert_eq!(inputs.instructions.as_deref(), instructions);

    let answer = answer.expect("the plugin answers");
    assert_eq!(&*answer.plugin, PLUGIN);
    assert_eq!(answer.result.messages, served().messages);
    assert_eq!(answer.result.summary, SUMMARY);
    assert!(
        answer
            .result
            .resume
            .is_some_and(|resume| !resume.is_empty())
    );
}

#[test]
fn an_outer_layer_keeps_its_own_prompts() {
    let source = format!(
        r#"maki.api.set_slot("{}", function(prev, req, ctx)
    req.system = "{USER_SYSTEM}"
    req.prompt = "{USER_PROMPT}"
    return prev(req, ctx)
end)"#,
        AgentSlot::Compact.name()
    );
    let (_, inputs) = compact(None, Some(&source));

    assert_eq!(inputs.system.as_deref(), Some(USER_SYSTEM));
    assert_eq!(inputs.prompt.as_deref(), Some(USER_PROMPT));
}
