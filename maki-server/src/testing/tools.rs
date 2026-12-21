//! Tools the suite's scripted model calls: one that meets the permission
//! prompt, one that stands in for a subagent asking through the root, one
//! that works until it is stopped or its stand-in subagent takes a message,
//! and one that streams to a live buffer while the run is otherwise quiet,
//! like a chatty `bash`.

use std::borrow::Cow;
use std::future::ready;
use std::sync::Arc;
use std::time::Duration;

use maki_agent::permissions::TaggedAnswer;
use maki_agent::tools::{
    BoxFuture, DescriptionContext, ExecFuture, HeaderFuture, HeaderResult, ParseError,
    PermissionScopes, Tool, ToolContext, ToolExecResult, ToolInvocation, ToolRegistry, ToolSource,
};
use maki_agent::{
    AgentEvent, AgentInput, Envelope, SessionControl, SharedBuf, SnapshotLine, SubagentInfo,
    ToolOutput,
};
use maki_config::ToolKey;
use maki_providers::{RequestOptions, ThinkingConfig};
use serde_json::{Value, json};
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::sleep;

pub(super) const GUARDED_TOOL: &str = "guarded";
pub(super) const DELEGATE_TOOL: &str = "delegate";
pub(super) const HOLD_TOOL: &str = "hold";
pub(super) const LIVE_TOOL: &str = "live";
/// What a live call writes to its buffer, a line at a time.
pub(super) const LIVE_LINES: [&str; 3] = ["compiling", "linking", "finished"];
/// How many lines a chatty live call writes, one each [`CHATTY_LINE_GAP`],
/// instead of [`LIVE_LINES`].
pub(super) const LINES_FIELD: &str = "lines";
/// `true` makes a held call open a stand-in subagent and wait on it.
pub(super) const SUBAGENT_FIELD: &str = "subagent";
/// What a held call answers once it was stopped.
pub(super) const STOPPED: &str = "stopped";
/// Starts what a held call answers once its stand-in subagent took a
/// message, see [`took`].
const TOOK: &str = "took";
const FAST: &str = "fast";
/// The stand-in subagent's own thinking, which the session's is not.
const SUBAGENT_THINKING_BUDGET: u32 = 2048;
pub(super) const TARGET_FIELD: &str = "target";
pub(super) const ANSWERABLE_FIELD: &str = "answerable";
/// The call the stand-in subagent asks about, under its own session.
pub(super) const SUBAGENT_CALL: &str = "toolu_child";
pub(super) const GUARDED_RAN: &str = "ran";
/// What the stand-in subagent answers when its ask came back unanswered.
pub(super) const NO_ANSWER: &str = "no answer";
const SUBAGENT_NAME: &str = "helper";
const SUBAGENT_SCOPE: &str = "child.txt";
const PLUGIN: &str = "api-suite";
const GUARDED_DESCRIPTION: &str = "Runs once the user allows its target.";
const DELEGATE_DESCRIPTION: &str = "Hands the work to a subagent.";
const HOLD_DESCRIPTION: &str = "Works until it is stopped.";
const LIVE_DESCRIPTION: &str = "Streams its output until it is stopped.";
/// Before each line of a live call, on the paused clock the suite runs on.
const LIVE_LINE_GAP: Duration = Duration::from_secs(1);
/// A hundred lines a second, like a `bash` that compiles.
pub const CHATTY_LINE_GAP: Duration = Duration::from_millis(10);
const CHATTY_LINE: &str = "line";
const REGISTER_FAILED: &str = "the suite's tools must register";

pub(super) fn registry() -> Arc<ToolRegistry> {
    let registry = ToolRegistry::new();
    let source = ToolSource {
        plugin: Arc::from(PLUGIN),
    };
    let tools: [Arc<dyn Tool>; 4] = [
        Arc::new(Guarded),
        Arc::new(Delegate),
        Arc::new(Hold),
        Arc::new(Live),
    ];
    for tool in tools {
        registry
            .register(tool, source.clone())
            .expect(REGISTER_FAILED);
    }
    Arc::new(registry)
}

struct Guarded;

struct GuardedCall {
    target: String,
}

impl Tool for Guarded {
    fn name(&self) -> &str {
        GUARDED_TOOL
    }

    fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
        GUARDED_DESCRIPTION.into()
    }

    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {TARGET_FIELD: {"type": "string"}}})
    }

    fn parse(&self, input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        let target = input[TARGET_FIELD].as_str().unwrap_or_default().to_owned();
        Ok(Box::new(GuardedCall { target }))
    }
}

impl ToolInvocation for GuardedCall {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(GUARDED_TOOL.into()))
    }

    fn permission_scopes(&self) -> BoxFuture<'_, Option<PermissionScopes>> {
        Box::pin(ready(Some(PermissionScopes::single(self.target.clone()))))
    }

    fn execute<'a>(self: Box<Self>, _ctx: &'a ToolContext) -> ExecFuture<'a> {
        let output = ToolOutput::Plain(GUARDED_RAN.into());
        Box::pin(ready(ToolExecResult::from(Ok(output))))
    }
}

/// Asks permission the way a subagent's relay does: a `PermissionRequest`
/// stamped with the subagent, answered on its own channel, which a session
/// nested in a subagent lacks. Its output is the answer it got.
struct Delegate;

struct DelegateCall {
    answerable: bool,
}

impl Tool for Delegate {
    fn name(&self) -> &str {
        DELEGATE_TOOL
    }

    fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
        DELEGATE_DESCRIPTION.into()
    }

    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {ANSWERABLE_FIELD: {"type": "boolean"}}})
    }

    fn parse(&self, input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        let answerable = input[ANSWERABLE_FIELD].as_bool().unwrap_or(true);
        Ok(Box::new(DelegateCall { answerable }))
    }
}

impl ToolInvocation for DelegateCall {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(DELEGATE_TOOL.into()))
    }

    fn execute<'a>(self: Box<Self>, ctx: &'a ToolContext) -> ExecFuture<'a> {
        Box::pin(async move {
            let (answer_tx, mut answers) = unbounded_channel();
            let subagent = SubagentInfo {
                parent_tool_use_id: ctx.tool_use_id.clone().unwrap_or_default(),
                name: SUBAGENT_NAME.into(),
                prompt: None,
                model: None,
                opts: None,
                answer_tx: self.answerable.then_some(answer_tx),
                control: Arc::default(),
                parent_call: None,
                plugin: None,
            };
            let request = Envelope {
                event: AgentEvent::PermissionRequest {
                    id: SUBAGENT_CALL.into(),
                    tool: ToolKey::native(GUARDED_TOOL),
                    scopes: vec![SUBAGENT_SCOPE.into()],
                    reason: None,
                },
                subagent: Some(subagent),
                run_id: ctx.event_tx.run_id(),
            };
            let asked = ctx.event_tx.send_envelope(request).is_ok() && self.answerable;
            let answer = match asked {
                true => ctx.cancel.race(answers.recv()).await.ok().flatten(),
                false => None,
            };
            let text = answer
                .and_then(|raw| TaggedAnswer::decode(&raw))
                .map_or_else(|| NO_ANSWER.to_owned(), |tagged| tagged.answer.encode());
            ToolExecResult::from(Ok(ToolOutput::Plain(text.into())))
        })
    }
}

/// The settings the stand-in subagent runs under, unlike the session's, so
/// a message handed to it shows whose settings it came under.
pub(super) fn subagent_options() -> RequestOptions {
    RequestOptions {
        thinking: ThinkingConfig::Budget(SUBAGENT_THINKING_BUDGET),
        fast: true,
        ..RequestOptions::default()
    }
}

/// What a held call answers once its stand-in subagent took `message`
/// under `thinking` and `fast`.
pub(super) fn took(message: &str, thinking: ThinkingConfig, fast: bool) -> String {
    format!("{TOOK} {message}, {thinking:?}, {FAST} {fast}")
}

/// Works until it is stopped. With `subagent` it opens a stand-in subagent
/// session where a host stops subagents, by its call's id, and waits on
/// that session instead of its own call, until it is stopped or takes a
/// message from its inbox.
struct Hold;

struct HoldCall {
    subagent: bool,
}

impl Tool for Hold {
    fn name(&self) -> &str {
        HOLD_TOOL
    }

    fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
        HOLD_DESCRIPTION.into()
    }

    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {SUBAGENT_FIELD: {"type": "boolean"}}})
    }

    fn parse(&self, input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        let subagent = input[SUBAGENT_FIELD].as_bool().unwrap_or_default();
        Ok(Box::new(HoldCall { subagent }))
    }
}

impl ToolInvocation for HoldCall {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(HOLD_TOOL.into()))
    }

    fn execute<'a>(self: Box<Self>, ctx: &'a ToolContext) -> ExecFuture<'a> {
        Box::pin(async move {
            let taken = match self.subagent {
                true => hold_subagent(ctx).await,
                false => {
                    ctx.cancel.cancelled().await;
                    None
                }
            };
            let output = taken.map_or_else(
                || STOPPED.to_owned(),
                |input| took(&input.message, input.thinking, input.fast),
            );
            ToolExecResult::from(Ok(ToolOutput::Plain(output.into())))
        })
    }
}

/// Hands the host a live buffer and writes [`LIVE_LINES`] to it, or as
/// many chatty lines as its input asks for, a line at a time, saying
/// nothing else. Then it works until it is stopped.
struct Live;

struct LiveCall {
    lines: Vec<String>,
    gap: Duration,
}

/// The `nth` line a chatty live call writes. Each differs, so a client's
/// fold shows any line lost, repeated or out of order.
pub fn chatty_line(nth: usize) -> String {
    format!("{CHATTY_LINE} {nth}")
}

impl Tool for Live {
    fn name(&self) -> &str {
        LIVE_TOOL
    }

    fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
        LIVE_DESCRIPTION.into()
    }

    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {LINES_FIELD: {"type": "integer"}}})
    }

    fn parse(&self, input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        let chatty = input[LINES_FIELD]
            .as_u64()
            .and_then(|count| usize::try_from(count).ok());
        let call = match chatty {
            Some(count) => LiveCall {
                lines: (0..count).map(chatty_line).collect(),
                gap: CHATTY_LINE_GAP,
            },
            None => LiveCall {
                lines: LIVE_LINES.map(String::from).into(),
                gap: LIVE_LINE_GAP,
            },
        };
        Ok(Box::new(call))
    }
}

impl ToolInvocation for LiveCall {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(LIVE_TOOL.into()))
    }

    fn execute<'a>(self: Box<Self>, ctx: &'a ToolContext) -> ExecFuture<'a> {
        let Self { lines, gap } = *self;
        Box::pin(async move {
            let buf = Arc::new(SharedBuf::default());
            let _ = ctx.event_tx.send(AgentEvent::LiveToolBuf {
                id: ctx.tool_use_id.clone().unwrap_or_default(),
                body: Arc::clone(&buf),
            });
            for line in lines {
                sleep(gap).await;
                buf.append(SnapshotLine::plain(line));
            }
            ctx.cancel.cancelled().await;
            ToolExecResult::from(Ok(ToolOutput::Plain(STOPPED.into())))
        })
    }
}

/// Speaks once as a subagent, so the host announces it, waits for its stop
/// or a message, and closes its stream, as a real subagent's relay does. A
/// message it takes is consumed as a real subagent's turn boundary does.
async fn hold_subagent(ctx: &ToolContext) -> Option<AgentInput> {
    let call = ctx.tool_use_id.clone().unwrap_or_default();
    let control = Arc::new(SessionControl::new(&ctx.cancel));
    let slot = ctx
        .subagent_cancels
        .insert_handle(call.clone(), control.handle());
    let info = SubagentInfo {
        parent_tool_use_id: call.clone(),
        name: SUBAGENT_NAME.into(),
        prompt: None,
        model: None,
        opts: Some(subagent_options()),
        answer_tx: None,
        control: Arc::clone(&control),
        parent_call: None,
        plugin: None,
    };
    let stamped = |event| Envelope {
        event,
        subagent: Some(info.clone()),
        run_id: ctx.event_tx.run_id(),
    };
    let text = AgentEvent::TextDelta {
        text: SUBAGENT_NAME.into(),
    };
    let _ = ctx.event_tx.send_envelope(stamped(text));
    let stop = control.token();
    let taken = tokio::select! {
        () = stop.cancelled() => None,
        () = control.wait_nonempty() => control.remove(0),
    };
    if let Some(input) = &taken {
        let consumed = AgentEvent::QueueItemConsumed {
            text: input.message.clone(),
            images: input.images.clone(),
        };
        let _ = ctx.event_tx.send_envelope(stamped(consumed));
    }
    ctx.subagent_cancels.retire(&call, slot);
    let _ = ctx
        .event_tx
        .send_envelope(stamped(AgentEvent::StreamClosed));
    taken
}
