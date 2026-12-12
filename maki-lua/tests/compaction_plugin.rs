//! The built-in compaction plugin, and the compaction examples from the hooks
//! docs run from the fixtures the docs show, layered on top of it.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use maki_agent::SessionMailbox;
use maki_agent::agent::{
    AgentCall, AgentSlot, CompactAnswer, CompactJob, CompactLink, CompactReason, CompactResult,
    Given, Served, SummaryCall, SummaryInputs, SummaryMode,
};
use maki_agent::cancel::CancelToken;
use maki_agent::tools::ToolRegistry;
use maki_lua::PluginHost;
use maki_lua::test_support::{fire_autocmd, runtime};
use maki_providers::test_support::isolated_home;
use maki_providers::{CompactionMark, ContentBlock, Message, Role};
use maki_storage::StateDir;
use maki_storage::id::MakiId;
use maki_storage::paths::session_data_dir;
use serde_json::json;
use tempfile::TempDir;
use test_case::test_case;
use tokio::join;
use tokio::time::timeout;

const FIXTURES: &str = "tests/fixtures/compaction_examples";
const PROMPTS: &str = "prompts";
const CHECKPOINT: &str = "checkpoint";
const ALWAYS_ON: &str = "always_on";
const INIT: &str = "init.lua";
const MANIFEST: &str = "plugin.toml";
const HOOKS_DOC: &str = "../site/docs/content/hooks/_index.md";
/// `load_plugin_file` loads every plugin under this name.
const USER_PLUGIN: &str = "user";
const MODEL: &str = "anthropic/claude-haiku-4-5";
const CONTEXT_WINDOW: u32 = 200_000;
const USABLE: u32 = 180_000;
/// Only reached when something is stuck, so a slow machine never trips it.
const TIMEOUT: Duration = Duration::from_secs(30);
const NEVER_ANSWERED: &str = "the compaction chain never answered";
const DOOR_UNOPENED: &str = "the chain never asked for the summary";
const NO_REQUEST: &str = "the idle timer never requested a compaction";
const INSTRUCTIONS: &str = "Keep the error codes.";
const USER_INSTRUCTIONS: &str = "user instructions";
const BLANK_INSTRUCTIONS: &str = "  ";
const ADDITIONAL: &str = "\n\nAdditional instructions:\n";
const QUESTION: &str = "What did we do so far?";
const SUMMARY: &str = "We fixed the parser.";
/// What the summary model thought before it answered, which a layer that
/// rebuilds the pair from `res.summary` leaves out.
const SUMMARY_THINKING: &str = "The parser fix is what matters.";

const PROMPTS_SYSTEM: &str = "You summarize coding sessions.";
const PROMPTS_USER: &str = "Summarize the session so far.";
const PROMPTS_RESUME: &str = "Carry on from the summary.";

const CHECKPOINT_SYSTEM: &str = "You write handoff checkpoints.";
const CHECKPOINT_TEMPLATE: &str = "Write the checkpoint: goal, state, next steps.";
const CHECKPOINT_UPDATE: &str = "Update the checkpoint with what happened since.";
const CHECKPOINT_HEADER: &str = "Checkpoint from the previous context:";
const CHECKPOINT_RESUME: &str = "Continue from the checkpoint.";
const CHECKPOINT_LEAD: &str = "Current checkpoint:\n";
/// The built-in plugin every test host loads from `plugins/compaction`.
const BUILTIN_PLUGIN: &str = "compaction";
const BUILTIN_HEADER_PREFIX: &str = "Context checkpoint from a previous compaction.";
const BUILTIN_LEAD: &str = "Current checkpoint (authoritative; carry forward every accepted decision and the next action):";

/// The example waits this long for an idle session. `defer_fn` with 0 fires
/// on the runtime's next tick, so the test swaps it in.
const IDLE_MS: &str = "4 * 60 * 1000";
const IDLE_NOW: &str = "0";
const TURN_END: &str = "TurnEnd";
const IDLE_CONTEXT_SIZE: u32 = 150_000;
const QUIET_CONTEXT_SIZE: u32 = 50_000;
const SMALL_REQUESTED: &str = "a session under the token floor requested a compaction";
const PROFILE: &str = "Prefers short answers.";
const NOTES: &str = "Parser rewrite half done.";
const PROFILE_FILE: &str = "profile.md";
const NOTES_FILE: &str = "notes.md";
const LOG_DIR: &str = "log";
const PROFILE_PREFIX: &str = "About the user:\n";
const LOG_PREFIX: &str = "Log:\n";
const NOTES_PREFIX: &str = "Notes on work in progress:\n";
const TOOL: &str = "bash";
/// The newest turn start within the example's six newest messages.
const CUT: usize = 6;
/// A user turn and its reply, the older part a narrowing layer reads.
const KEPT: usize = 2;
const NARROW_SYSTEM: &str = "narrow system";
const NARROW_PROMPT: &str = "narrow prompt";
const THROWS: &str = r#"error("boom")"#;
const OFF_CONTRACT: &str = "return { summary = res.summary }";
const OVERSIZED: &str = r#"return {
        messages = { { role = "user", content = { { type = "text", text = string.rep("x", 4096) } } } },
        summary = res.summary,
    }"#;
const TINY_BUDGET: u32 = 1;
const LOGGING_LAYER: &str = r#"local res = prev(req, ctx)
    maki.log.info(res.summary)
    return res"#;
const RESUME_LAYER: &str = r#"local res = prev(req, ctx)
    res.resume = "Go on."
    return res"#;
/// The plugin an outer layer is loaded as, above one loaded as [`USER_PLUGIN`].
const NOTICE_PLUGIN: &str = "notice";
const NOTICE_SUMMARY_LAYER: &str = r#"local res = prev(req, ctx)
    res.summary = res.summary .. " (checkpoint)"
    return res"#;
const NOTICE_MESSAGE_LAYER: &str = r#"local res = prev(req, ctx)
    table.insert(res.messages, { role = "user", content = { { type = "text", text = "Checked." } } })
    return res"#;
/// The "adds a request" layer from the hooks docs.
const ADDS_A_REQUEST: &str = r#"req.instructions = (req.instructions and req.instructions .. "\n" or "")
    .. "List every failing test by name."
  return prev(req, ctx)"#;
/// [`INSTRUCTIONS`] with the line [`ADDS_A_REQUEST`] appends.
const INSTRUCTIONS_AND_ADDED: &str = "Keep the error codes.\nList every failing test by name.";
/// Builds on the prompt an outer layer set without reading the instructions.
const EXTENDS_PROMPT: &str = r#"req.prompt = req.prompt .. "\nBe brief."
  return prev(req, ctx)"#;
/// Reads the instructions only after its prompt is set, so it placed none.
const LOGS_AFTER_PROMPT: &str = r#"req.prompt = "Summarize the work."
  maki.log.info(req.instructions)
  return prev(req, ctx)"#;
/// Profile, log and notes lead the new window.
const MEMORY_MESSAGES: usize = 3;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(FIXTURES)
        .join(name)
}

fn text(role: Role, body: &str) -> Message {
    Message {
        role,
        content: vec![ContentBlock::Text {
            text: body.to_owned(),
        }],
        ..Default::default()
    }
}

fn hidden(body: &str) -> Message {
    Message {
        display_text: Some(String::new()),
        ..text(Role::User, body)
    }
}

fn tool_pair(id: &str) -> [Message; 2] {
    [
        Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(id, TOOL, json!({ "command": "ls" }))],
            ..Default::default()
        },
        Message {
            role: Role::User,
            content: vec![ContentBlock::tool_result(id, "ok", false)],
            ..Default::default()
        },
    ]
}

fn text_of(message: &Message) -> &str {
    match message.content.as_slice() {
        [ContentBlock::Text { text }] => text,
        other => panic!("expected one text block, got {other:?}"),
    }
}

/// The pair a layer rebuilds from `res.summary`.
fn summary_pair() -> Vec<Message> {
    vec![text(Role::User, QUESTION), text(Role::Assistant, SUMMARY)]
}

/// The pair maki serves: the reply keeps the model's thinking.
fn served_pair() -> Vec<Message> {
    let reply = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Thinking {
                thinking: SUMMARY_THINKING.to_owned(),
                signature: None,
                reasoning_id: None,
                progress_update: false,
            },
            ContentBlock::Text {
                text: SUMMARY.to_owned(),
            },
        ],
        ..Default::default()
    };
    vec![text(Role::User, QUESTION), reply]
}

fn builtins() -> (Arc<ToolRegistry>, PluginHost) {
    let reg = Arc::new(ToolRegistry::new());
    let host = PluginHost::with_all_builtins(Arc::clone(&reg)).unwrap();
    (reg, host)
}

/// What sits above the built-in.
enum Outer {
    Nothing,
    Source(&'static str),
    Fixture(&'static str),
}

fn layered(outer: Outer) -> (Arc<ToolRegistry>, PluginHost) {
    let (reg, host) = builtins();
    load_outer(&host, outer, USER_PLUGIN);
    (reg, host)
}

/// Loads {outer} above the layers {host} has, a source as {plugin}.
fn load_outer(host: &PluginHost, outer: Outer, plugin: &str) {
    match outer {
        Outer::Nothing => {}
        Outer::Source(body) => host.load_source(plugin, &compact_layer(body)).unwrap(),
        Outer::Fixture(name) => load_file(host, &fixture(name).join(INIT)),
    }
}

fn compact_layer(body: &str) -> String {
    format!(
        r#"maki.api.set_slot("{}", function(prev, req, ctx)
    {body}
end)"#,
        AgentSlot::Compact.name()
    )
}

fn load_file(host: &PluginHost, init: &Path) {
    host.load_plugin_file(init)
        .unwrap_or_else(|e| panic!("{} failed:\n{e}", init.display()));
}

/// One firing of `agent.compact` over all of `transcript`.
struct Firing<'a> {
    reason: CompactReason,
    instructions: Option<&'a str>,
    transcript: Vec<Message>,
    previous: Option<CompactionMark>,
    session_id: Option<&'a str>,
    budget: Option<u32>,
}

impl Firing<'_> {
    fn manual(transcript: Vec<Message>) -> Self {
        Self {
            reason: CompactReason::Manual,
            instructions: None,
            transcript,
            previous: None,
            session_id: None,
            budget: None,
        }
    }
}

struct Fired {
    answer: Option<CompactAnswer>,
    /// What the summary was asked with.
    served: SummaryInputs,
    link: Arc<CompactLink>,
}

/// Fires `agent.compact` and serves the summary pair the agent would.
fn compact(reg: &ToolRegistry, firing: Firing<'_>) -> Fired {
    let hook = reg
        .agent_hook()
        .expect("the plugin host installs one at boot");
    let (link, calls) = CompactLink::new();
    let req = CompactJob {
        reason: firing.reason,
        instructions: firing.instructions.map(str::to_owned),
        model: MODEL.to_owned(),
        usable: USABLE,
        window: CONTEXT_WINDOW,
        summarized: firing.transcript.len(),
        transcript: Arc::new(firing.transcript),
        previous: firing.previous,
        budget: firing.budget,
        link: Arc::clone(&link),
    };
    let cancel = CancelToken::none();
    let call = AgentCall {
        session_id: firing.session_id,
        task_id: None,
        model: MODEL,
        context_size: 0,
        context_window: CONTEXT_WINDOW,
        cancel: &cancel,
    };
    let served = CompactResult {
        messages: served_pair(),
        summary: SUMMARY.to_owned(),
        resume: None,
    };
    let serve = async {
        let SummaryCall { inputs, reply } = calls.await.expect(DOOR_UNOPENED);
        reply
            .send(Ok(Served {
                result: served,
                mode: inputs.mode,
                input_tokens: 0,
            }))
            .expect("the chain awaits the summary");
        inputs
    };
    let (answer, served) = runtime()
        .block_on(async {
            timeout(TIMEOUT, async { join!(hook.compact(req, &call), serve) }).await
        })
        .expect(NEVER_ANSWERED);
    Fired {
        answer,
        served,
        link,
    }
}

fn first_turn() -> Vec<Message> {
    vec![
        text(Role::User, "Fix the parser."),
        text(Role::Assistant, "Fixed."),
    ]
}

fn glued(prompt: &str) -> Option<&str> {
    prompt.split_once(ADDITIONAL).map(|(_, extra)| extra)
}

/// The built-in writes the checkpoint prompts and leaves the instructions to
/// maki when there is nothing to anchor. It owns the result, so it takes the
/// credit.
#[test_case(None ; "no_instructions")]
#[test_case(Some(INSTRUCTIONS) ; "with_instructions")]
fn the_builtin_writes_the_checkpoint_and_leaves_the_instructions_to_maki(
    instructions: Option<&str>,
) {
    let (reg, _host) = builtins();

    let Fired { answer, served, .. } = compact(
        &reg,
        Firing {
            instructions,
            ..Firing::manual(first_turn())
        },
    );

    assert!(
        served
            .system
            .is_some_and(|system| !system.trim().is_empty())
    );
    let prompt = served.prompt.expect("the plugin sets the prompt");
    assert_eq!(glued(&prompt), None);
    assert_eq!(served.placed_instructions, None);
    assert_eq!(served.instructions.as_deref(), instructions);

    let answer = answer.expect("the checkpoint stands");
    assert_eq!(answer.plugin.as_deref(), Some(BUILTIN_PLUGIN));
    assert_eq!(answer.result.summary, SUMMARY);
    assert_checkpoint_pair(&answer.result.messages);
    assert!(
        answer
            .result
            .resume
            .is_some_and(|resume| !resume.is_empty())
    );
}

fn assert_checkpoint_pair(messages: &[Message]) {
    assert_eq!(messages.len(), 2);
    let header = &messages[0];
    assert_eq!(header.role, Role::User);
    assert_eq!(header.display_text.as_deref(), Some(""));
    assert!(
        text_of(header).starts_with(BUILTIN_HEADER_PREFIX),
        "{}",
        text_of(header)
    );
    assert_eq!(messages[1], text(Role::Assistant, SUMMARY));
}

/// A later compaction anchors the checkpoint it wrote, slices the pair out of
/// the input and places the instructions last, so maki appends nothing.
#[test]
fn the_builtin_anchors_the_previous_checkpoint() {
    let (reg, _host) = builtins();
    let first = compact(&reg, Firing::manual(first_turn()));
    let checkpoint = first.answer.expect("the first compaction answers").result;
    let previous = checkpoint.messages.len();
    let since = [
        text(Role::User, "Add a test."),
        text(Role::Assistant, "Added."),
    ];
    let transcript = [checkpoint.messages, since.to_vec()].concat();

    let Fired { answer, served, .. } = compact(
        &reg,
        Firing {
            instructions: Some(INSTRUCTIONS),
            previous: Some(CompactionMark {
                len: previous,
                plugin: Some(BUILTIN_PLUGIN.to_owned()),
            }),
            ..Firing::manual(transcript)
        },
    );

    assert_eq!(
        served.input,
        Some(
            (previous..previous + since.len())
                .map(Given::Transcript)
                .collect::<Vec<_>>()
        )
    );
    let prompt = served.prompt.expect("the plugin sets the prompt");
    assert!(prompt.starts_with(BUILTIN_LEAD), "{prompt}");
    assert!(prompt.contains(SUMMARY), "{prompt}");
    assert!(
        prompt.ends_with(&format!("{ADDITIONAL}{INSTRUCTIONS}")),
        "{prompt}"
    );
    assert_eq!(served.placed_instructions.as_deref(), Some(INSTRUCTIONS));
    let answer = answer.expect("the checkpoint stands");
    assert_eq!(answer.plugin.as_deref(), Some(BUILTIN_PLUGIN));
    assert_checkpoint_pair(&answer.result.messages);
}

/// A checkpoint too large for the summary prompt stays in the transcript, so
/// the summarizer reads it as conversation instead of failing every retry.
#[test]
fn the_builtin_drops_an_anchor_that_does_not_fit() {
    let (reg, _host) = builtins();
    let huge = "x".repeat(4 * USABLE as usize);
    let previous = [
        hidden("Context checkpoint from a previous compaction."),
        text(Role::Assistant, &huge),
    ];

    let Fired { served, .. } = compact(
        &reg,
        Firing {
            instructions: Some(INSTRUCTIONS),
            previous: Some(CompactionMark {
                len: previous.len(),
                plugin: Some(BUILTIN_PLUGIN.to_owned()),
            }),
            ..Firing::manual(previous.to_vec())
        },
    );

    assert_eq!(served.input, None);
    let prompt = served.prompt.expect("the plugin sets the prompt");
    assert!(!prompt.contains(BUILTIN_LEAD), "{prompt}");
    assert_eq!(served.placed_instructions, None);
}

/// Instructions an outer layer edits reach maki as edited, and blank ones
/// as none.
#[test_case(USER_INSTRUCTIONS, Some(USER_INSTRUCTIONS) ; "edited")]
#[test_case(BLANK_INSTRUCTIONS, None ; "blanked")]
fn an_outer_layers_instructions_reach_maki(edited: &str, expected: Option<&str>) {
    let (reg, host) = builtins();
    let body = format!(r#"req.instructions = "{edited}" return prev(req, ctx)"#);
    host.load_source(USER_PLUGIN, &compact_layer(&body))
        .unwrap();

    let Fired { served, .. } = compact(
        &reg,
        Firing {
            instructions: Some(INSTRUCTIONS),
            ..Firing::manual(first_turn())
        },
    );

    assert_eq!(served.instructions.as_deref(), expected);
    assert_eq!(served.placed_instructions, None);
    let prompt = served.prompt.expect("the plugin sets the prompt");
    assert_eq!(glued(&prompt), None);
}

/// The example reads the instructions and places them itself, so maki adds
/// them nowhere else.
#[test]
fn prompts_example_replaces_the_prompts() {
    let (reg, _host) = layered(Outer::Fixture(PROMPTS));

    let Fired { answer, served, .. } = compact(
        &reg,
        Firing {
            instructions: Some(INSTRUCTIONS),
            ..Firing::manual(first_turn())
        },
    );

    assert_eq!(served.system.as_deref(), Some(PROMPTS_SYSTEM));
    assert_eq!(
        served.prompt,
        Some(format!("{PROMPTS_USER}{ADDITIONAL}{INSTRUCTIONS}"))
    );
    assert_eq!(served.placed_instructions.as_deref(), Some(INSTRUCTIONS));
    let answer = answer.expect("the example answers");
    assert_eq!(answer.plugin.as_deref(), Some(USER_PLUGIN));
    assert_eq!(answer.result.messages, summary_pair());
    assert_eq!(answer.result.resume.as_deref(), Some(PROMPTS_RESUME));
}

/// With nothing new, `table.move` into `{}` gives an untagged empty table,
/// which reads as the empty list it can only be. The second firing gets
/// `req.previous` because the example wrote that head.
#[test_case(vec![text(Role::User, "Add a test."), text(Role::Assistant, "Added.")] ; "update")]
#[test_case(Vec::new() ; "nothing_new")]
fn checkpoint_example_updates_the_previous_checkpoint(since: Vec<Message>) {
    let (reg, _host) = layered(Outer::Fixture(CHECKPOINT));
    let Fired { answer, served, .. } = compact(
        &reg,
        Firing {
            instructions: Some(INSTRUCTIONS),
            ..Firing::manual(first_turn())
        },
    );
    assert_eq!(served.system.as_deref(), Some(CHECKPOINT_SYSTEM));
    assert_eq!(
        served.prompt,
        Some(format!("{CHECKPOINT_TEMPLATE}{ADDITIONAL}{INSTRUCTIONS}"))
    );
    assert_eq!(served.placed_instructions.as_deref(), Some(INSTRUCTIONS));
    assert_eq!(served.input, None);
    let checkpoint = answer.expect("the example answers").result;
    assert_eq!(
        checkpoint.messages,
        [hidden(CHECKPOINT_HEADER), text(Role::Assistant, SUMMARY)]
    );
    assert_eq!(checkpoint.resume.as_deref(), Some(CHECKPOINT_RESUME));
    let previous = checkpoint.messages.len();
    let transcript = [checkpoint.messages, since.clone()].concat();

    let Fired { answer, served, .. } = compact(
        &reg,
        Firing {
            instructions: Some(INSTRUCTIONS),
            previous: Some(CompactionMark {
                len: previous,
                plugin: Some(USER_PLUGIN.to_owned()),
            }),
            ..Firing::manual(transcript)
        },
    );

    assert_eq!(
        served.input,
        Some(
            (previous..previous + since.len())
                .map(Given::Transcript)
                .collect::<Vec<_>>()
        )
    );
    assert_eq!(
        served.prompt,
        Some(format!(
            "{CHECKPOINT_LEAD}{SUMMARY}\n\n{CHECKPOINT_UPDATE}\n\n{CHECKPOINT_TEMPLATE}{ADDITIONAL}{INSTRUCTIONS}"
        ))
    );
    assert_eq!(
        answer.expect("the example answers").plugin.as_deref(),
        Some(USER_PLUGIN)
    );
}

/// Credit names the layer that replaced `messages` or `summary`. Passing
/// maki's summary up, or only setting `resume` on it, is no credit. The
/// author is whoever wrote `messages`.
#[test_case(Outer::Nothing, Some(BUILTIN_PLUGIN) ; "builtin_only")]
#[test_case(Outer::Source(LOGGING_LAYER), Some(BUILTIN_PLUGIN) ; "logging_pass_through")]
#[test_case(Outer::Fixture(PROMPTS), Some(USER_PLUGIN) ; "example_1")]
#[test_case(Outer::Source(RESUME_LAYER), Some(BUILTIN_PLUGIN) ; "resume_only")]
fn credit_goes_to_the_layer_that_replaced_messages(outer: Outer, credited: Option<&str>) {
    let (reg, _host) = layered(outer);

    let Fired { answer, .. } = compact(&reg, Firing::manual(first_turn()));

    let answer = answer.expect("the chain answers");
    assert_eq!(answer.plugin.as_deref(), credited);
    assert_eq!(answer.author.as_deref(), credited);
}

/// A layer above the checkpoint example that only edits the summary takes
/// the credit, while the head, and so the next `req.previous`, stays the
/// example's. One that edits the list in place wrote the head.
#[test_case(NOTICE_SUMMARY_LAYER, USER_PLUGIN ; "summary_edit")]
#[test_case(NOTICE_MESSAGE_LAYER, NOTICE_PLUGIN ; "messages_edit")]
fn the_head_goes_to_the_layer_that_wrote_the_messages(notice: &str, author: &str) {
    let (reg, host) = layered(Outer::Fixture(CHECKPOINT));
    host.load_source(NOTICE_PLUGIN, &compact_layer(notice))
        .unwrap();

    let Fired { answer, .. } = compact(&reg, Firing::manual(first_turn()));

    let answer = answer.expect("the chain answers");
    assert_eq!(answer.plugin.as_deref(), Some(NOTICE_PLUGIN));
    assert_eq!(answer.author.as_deref(), Some(author));
}

/// Each instruction line is in the prompt exactly when the prompt's owners
/// say they placed it, so maki appends the rest once, in any load order.
#[test_case([Outer::Source(ADDS_A_REQUEST), Outer::Fixture(PROMPTS)], Some(INSTRUCTIONS) ; "owner_outer")]
#[test_case([Outer::Fixture(PROMPTS), Outer::Source(ADDS_A_REQUEST)], Some(INSTRUCTIONS_AND_ADDED) ; "owner_inner")]
#[test_case([Outer::Source(EXTENDS_PROMPT), Outer::Fixture(PROMPTS)], Some(INSTRUCTIONS) ; "inner_extends_the_owners_prompt")]
#[test_case([Outer::Source(LOGS_AFTER_PROMPT), Outer::Nothing], None ; "logs_instructions_after_setting_its_prompt")]
fn every_instruction_line_is_placed_or_left_to_maki(layers: [Outer; 2], placed: Option<&str>) {
    let (reg, host) = builtins();
    for layer in layers {
        load_outer(&host, layer, NOTICE_PLUGIN);
    }

    let Fired { served, .. } = compact(
        &reg,
        Firing {
            instructions: Some(INSTRUCTIONS),
            ..Firing::manual(first_turn())
        },
    );

    assert_eq!(served.placed_instructions.as_deref(), placed);
    let prompt = served.prompt.expect("the owner sets the prompt");
    let instructions = served.instructions.expect("instructions reach maki");
    assert!(instructions.lines().any(|line| line == INSTRUCTIONS));
    for line in instructions.lines() {
        let in_placed = placed.is_some_and(|placed| placed.lines().any(|p| p == line));
        assert_eq!(prompt.contains(line), in_placed, "{line:?} in {prompt:?}");
    }
}

/// The outer layer reads only the older part, then fails one way or
/// another. Nothing the chain read stands, and the host's own summary asks
/// for the whole part with the prompts the layers chose.
#[test_case(THROWS, None, true ; "throws_after_prev_builtin_on")]
#[test_case(THROWS, None, false ; "throws_after_prev_builtin_off")]
#[test_case("return nil", None, true ; "returns_nil_builtin_on")]
#[test_case("return nil", None, false ; "returns_nil_builtin_off")]
#[test_case(OFF_CONTRACT, None, true ; "off_contract_builtin_on")]
#[test_case(OFF_CONTRACT, None, false ; "off_contract_builtin_off")]
#[test_case(OVERSIZED, Some(TINY_BUDGET), true ; "over_budget_builtin_on")]
#[test_case(OVERSIZED, Some(TINY_BUDGET), false ; "over_budget_builtin_off")]
fn a_failed_narrowing_layer_never_lands_a_partial_summary(
    ending: &str,
    budget: Option<u32>,
    builtin: bool,
) {
    let reg = Arc::new(ToolRegistry::new());
    let host = match builtin {
        true => PluginHost::with_all_builtins(Arc::clone(&reg)),
        false => PluginHost::new(Arc::clone(&reg)),
    }
    .unwrap();
    let body = format!(
        r#"req.system = "{NARROW_SYSTEM}"
    req.prompt = "{NARROW_PROMPT}"
    req.input = table.move(req:messages(), 1, {KEPT}, 1, {{}})
    local res = prev(req, ctx)
    {ending}"#
    );
    host.load_source(USER_PLUGIN, &compact_layer(&body))
        .unwrap();

    let Fired {
        answer,
        served,
        link,
    } = compact(
        &reg,
        Firing {
            budget,
            ..Firing::manual(busy_transcript())
        },
    );

    assert_eq!(
        served.input,
        Some((0..KEPT).map(Given::Transcript).collect::<Vec<_>>())
    );
    assert!(answer.is_none(), "a partial summary must not land");
    let asked = link.asked().expect("the layers asked");
    assert_eq!(asked.system.as_deref(), Some(NARROW_SYSTEM));
    assert_eq!(asked.prompt.as_deref(), Some(NARROW_PROMPT));
}

/// A user turn, a tool pair, a reply, three times over: the example keeps
/// the last user turn and what follows it verbatim.
fn busy_transcript() -> Vec<Message> {
    let mut transcript = vec![
        text(Role::User, "Read the parser."),
        text(Role::Assistant, "Reading."),
        text(Role::User, "Now list the tests."),
    ];
    transcript.extend(tool_pair("c1"));
    transcript.extend([
        text(Role::Assistant, "Listed."),
        text(Role::User, "Run them."),
    ]);
    transcript.extend(tool_pair("c2"));
    transcript.push(text(Role::Assistant, "All green."));
    transcript
}

/// Needs nextest: the session data lands under an isolated home. The quiet
/// session ends its turn first, so a timer it armed by mistake would fire
/// about when the idle one does.
#[test]
fn always_on_example_compacts_an_idle_session_in_the_background() {
    let _home = isolated_home();
    let state = StateDir::resolve().unwrap();
    let id = MakiId::generate();
    let sid = id.to_string();
    let mailbox = SessionMailbox::register(id);
    let data = session_data_dir(state.path(), id).join(USER_PLUGIN);
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join(PROFILE_FILE), PROFILE).unwrap();
    fs::write(data.join(NOTES_FILE), NOTES).unwrap();

    let plugin = TempDir::new().unwrap();
    let source = fs::read_to_string(fixture(ALWAYS_ON).join(INIT)).unwrap();
    assert!(source.contains(IDLE_MS));
    fs::write(plugin.path().join(INIT), source.replace(IDLE_MS, IDLE_NOW)).unwrap();
    fs::copy(
        fixture(ALWAYS_ON).join(MANIFEST),
        plugin.path().join(MANIFEST),
    )
    .unwrap();
    let (reg, host) = builtins();
    load_file(&host, &plugin.path().join(INIT));

    let quiet = MakiId::generate();
    let quiet_mailbox = SessionMailbox::register(quiet);
    let events = host.event_handle();
    fire_autocmd(
        &events,
        TURN_END,
        json!({ "session_id": quiet.to_string(), "context_size": QUIET_CONTEXT_SIZE }),
    );
    fire_autocmd(
        &events,
        TURN_END,
        json!({ "session_id": &sid, "context_size": IDLE_CONTEXT_SIZE }),
    );
    runtime()
        .block_on(async { timeout(TIMEOUT, mailbox.next_compact()).await })
        .expect(NO_REQUEST);
    assert!(quiet_mailbox.take_compact().is_none(), "{SMALL_REQUESTED}");

    let transcript = busy_transcript();
    let compact_now = |reason| {
        compact(
            &reg,
            Firing {
                reason,
                instructions: Some(INSTRUCTIONS),
                session_id: Some(sid.as_str()),
                ..Firing::manual(transcript.clone())
            },
        )
    };

    let Fired { answer, served, .. } = compact_now(CompactReason::Auto);

    assert_eq!(served.input, None);
    assert_eq!(
        answer.expect("the summary stands").plugin.as_deref(),
        Some(BUILTIN_PLUGIN)
    );

    let Fired { answer, served, .. } = compact_now(CompactReason::Requested);

    assert_eq!(served.mode, SummaryMode::Summary);
    assert_eq!(
        served.input,
        Some((0..CUT).map(Given::Transcript).collect::<Vec<_>>())
    );
    let answer = answer.expect("the example answers");
    assert_eq!(answer.plugin.as_deref(), Some(USER_PLUGIN));
    let messages = answer.result.messages;
    let (memory, recent) = messages.split_at(MEMORY_MESSAGES);
    assert!(memory.iter().all(|m| m.display_text.as_deref() == Some("")));
    assert_eq!(text_of(&memory[0]), format!("{PROFILE_PREFIX}{PROFILE}"));
    let log = text_of(&memory[1]);
    assert!(
        log.starts_with(LOG_PREFIX) && log.contains(SUMMARY),
        "{log}"
    );
    assert_eq!(text_of(&memory[2]), format!("{NOTES_PREFIX}{NOTES}"));
    assert_eq!(recent, &transcript[CUT..]);
    let logs: Vec<_> = fs::read_dir(data.join(LOG_DIR))
        .unwrap()
        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert!(
        matches!(logs.as_slice(), [day] if day.contains(SUMMARY)),
        "{logs:?}"
    );

    let Fired { answer, served, .. } = compact_now(CompactReason::Requested);

    assert_eq!(served.input, None);
    assert_eq!(
        answer.expect("the summary stands").plugin.as_deref(),
        Some(BUILTIN_PLUGIN)
    );
}

#[test]
fn docs_show_the_tested_examples() {
    let docs = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(HOOKS_DOC)).unwrap();
    for example in [PROMPTS, CHECKPOINT, ALWAYS_ON] {
        let source = fs::read_to_string(fixture(example).join(INIT)).unwrap();
        assert!(
            docs.contains(&source),
            "{HOOKS_DOC} lacks the {example} example"
        );
    }
}
