//! A session a host ran for `maki -p`, opened in a tab.

use std::borrow::Cow;
use std::future::ready;

use futures::StreamExt;
use maki_agent::tools::{
    DescriptionContext, ExecFuture, HeaderFuture, HeaderResult, ParseError, Tool, ToolContext,
    ToolExecResult, ToolInvocation, ToolSource,
};
use maki_agent::{EventSender, RunLedger, TextOutput};
use maki_protocol::{
    AskKinds, Attendance, BackgroundMode, ClientInfo, ClientKind, Command, CommandKey,
    ExcludedTools, OpenSession as HostOpen, Policy, PromptInput, QuestionMode, SessionApi,
    SessionEvent, StartConfig, SubscribeRequest, Subscriber, UiSupport,
};
use maki_server::testing::{ScriptedProvider, ScriptedStack, Turn};
use maki_server::{HostParams, LocalHost};
use serde_json::{Value, json};
use tokio::runtime::Runtime;

use super::*;

const PRINT: &str = "print";
const PROMPT: &str = "where does the login fail?";
const REPLY: &str = "It fails in the cookie check.";
const OUTPUT: &str = "the cookie expires early";
const HELPER_REPLY: &str = "read cookie.rs, line 40";
const HELPER_MODEL: &str = "scripted/helper";
const HELPER_COST: f64 = 0.25;
const HELPER_TOKENS: u64 = 900;
/// The session's own and the helper's.
const BILLED_MODELS: usize = 2;

/// Answers with a subagent, billed and handed over the way the real tool does.
struct Research;

struct ResearchCall;

impl Tool for Research {
    fn name(&self) -> &str {
        TASK_TOOL
    }

    fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
        TASK_TOOL.into()
    }

    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    fn parse(&self, _input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        Ok(Box::new(ResearchCall))
    }
}

impl ToolInvocation for ResearchCall {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(RESEARCH_NAME.into()))
    }

    fn execute<'a>(self: Box<Self>, ctx: &'a ToolContext) -> ExecFuture<'a> {
        let id = ctx.tool_use_id.clone().unwrap();
        research(&id, &ctx.event_tx, &ctx.ledger);
        Box::pin(ready(ToolExecResult::from(Ok(output()))))
    }
}

fn output() -> ToolOutput {
    ToolOutput::Plain(TextOutput {
        state: Some(json!({ "rows": 1 })),
        ..OUTPUT.into()
    })
}

fn helper_reply() -> Message {
    Message {
        role: Role::Assistant,
        content: vec![ContentBlock::Text {
            text: HELPER_REPLY.into(),
        }],
        ..Message::default()
    }
}

fn research(id: &str, events: &EventSender, ledger: &Arc<RunLedger>) {
    let info = SubagentInfo {
        parent_tool_use_id: id.into(),
        name: RESEARCH_NAME.into(),
        prompt: None,
        model: Some(HELPER_MODEL.into()),
        opts: None,
        answer_tx: None,
        control: Arc::default(),
        parent_call: None,
        plugin: None,
    };
    let say = |event| {
        let subagent = Some(info.clone());
        let run_id = events.run_id();
        let _ = events.send_envelope(Envelope {
            event,
            subagent,
            run_id,
        });
    };
    let usage = TokenUsage {
        input: HELPER_TOKENS,
        ..TokenUsage::default()
    };
    RunLedger::child(ledger).add(usage, Some(HELPER_COST), None);
    let (provider, model) = HELPER_MODEL.split_once('/').unwrap();
    say(AgentEvent::TurnComplete(Box::new(TurnCompleteEvent {
        message: helper_reply(),
        usage,
        model: model.into(),
        provider: provider.into(),
        cost: Some(HELPER_COST),
        subsidised_list_cost: None,
        context_size: None,
        context_window: 0,
        stop_reason: None,
        duration_ms: 0,
        ttft_ms: None,
    })));
    let _ = events.send(AgentEvent::SubagentHistory {
        tool_use_id: id.into(),
        messages: vec![Message::user(PROMPT.into()), helper_reply()],
    });
    say(AgentEvent::StreamClosed);
}

/// One prompt, as `maki -p` sends it.
async fn print(dir: &StateDir) -> MakiId {
    let registry = ToolRegistry::new();
    let plugin = Arc::from(TASK_TOOL);
    registry
        .register(Arc::new(Research), ToolSource { plugin })
        .unwrap();
    let script = vec![Turn::tool(TASK_ID, TASK_TOOL, json!({})), Turn::Text(REPLY)];
    let stack = ScriptedStack::with_registry(ScriptedProvider::new(script), Arc::new(registry));
    let host = LocalHost::new(HostParams::new(Arc::new(stack), dir.clone()));
    let open = HostOpen::New {
        id: None,
        cwd: dir.path().to_path_buf(),
        policy: Policy {
            background: BackgroundMode::Blocking,
            questions: QuestionMode::Excluded,
            tools: ExcludedTools::default(),
        },
        config: StartConfig {
            yolo: Some(true),
            ..StartConfig::default()
        },
        mcp_servers: Vec::new(),
    };
    let session = host.open(open).await.unwrap().id;
    let request = SubscribeRequest {
        session: session.clone(),
        subscriber: Subscriber {
            attendance: Attendance::Interactive,
            asks: AskKinds::default(),
            ui: UiSupport::default(),
            client: ClientInfo {
                name: PRINT.into(),
                version: String::new(),
                kind: ClientKind::Print,
            },
        },
        resume: None,
        rebind: None,
    };
    let mut subscription = host.subscribe(request).await.unwrap();
    let input = PromptInput {
        text: PROMPT.into(),
        images: Vec::new(),
    };
    let key = CommandKey(PRINT.into());
    host.send(&subscription.id, key, Command::Prompt { input })
        .await
        .unwrap();
    while let Some(told) = subscription.events.next().await {
        if told.origin.is_none() && matches!(told.event, SessionEvent::RunEnded { .. }) {
            break;
        }
    }
    host.close(session.clone()).await.unwrap();
    session.0.parse().unwrap()
}

/// The tab shows all of it: the output with what its plugin draws it from, the
/// subagent in a tab of its own, and the bill by model.
#[test]
fn a_print_session_resumes_with_all_it_did() {
    let (_tmp, dir, _writer, mut app) = tempdir_app();
    let id = Runtime::new().unwrap().block_on(print(&dir));

    load_session(&mut app, id, &ScriptedProvider::model());

    let session = &app.state.session;
    let kept = &session.tool_outputs()[TASK_ID];
    assert_eq!(kept.as_text(), OUTPUT);
    assert_eq!(kept.state(), output().state());
    assert_eq!(session.usage_by_spec().len(), BILLED_MODELS);
    let helper = &session.usage_by_spec()[HELPER_MODEL];
    assert_eq!(
        (helper.input, helper.cost),
        (HELPER_TOKENS, Some(HELPER_COST))
    );
    let main = &session.usage_by_spec()[&session.model];
    let billed = main.input + helper.input;
    assert_eq!(session.token_usage.input, billed);
    let paid = main.cost.unwrap_or_default() + HELPER_COST;
    assert_eq!(app.state.cost, Some(paid));

    let shown = rendered(&mut app);
    for text in [PROMPT, OUTPUT, REPLY] {
        assert!(shown.contains(text), "{text:?} is not in {shown}");
    }

    let chat = &app.chats[1];
    assert_eq!(chat.name, RESEARCH_NAME);
    assert_eq!(chat.model_id.as_deref(), Some(HELPER_MODEL));
    assert_eq!(chat.cost, Some(HELPER_COST));
    assert_eq!(chat.task_status(), TaskStatus::Done);
    let tasks = serde_json::to_value(app.tasks()).unwrap();
    assert!(tasks[1][ENDED_AT_KEY].is_u64());

    app.active_chat = 1;
    let shown = rendered(&mut app);
    assert!(shown.contains(HELPER_REPLY), "{shown}");
}
