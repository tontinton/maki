//! Tools the suite's scripted model calls: one that meets the permission
//! prompt, one that stands in for a subagent asking through the root, one
//! that works until it is stopped or its stand-in subagent takes a message,
//! one that streams to a live buffer while the run is otherwise quiet, like a
//! chatty `bash`, one that moves to the background and ends there, one whose
//! stand-in subagent outlives its run, one that asks a question from the
//! background, and one that messages the work of the last two. And `question`,
//! which a host answers only where a plugin brings it.

use std::borrow::Cow;
use std::future::{Future, ready};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

use maki_agent::cancel::CancelSlot;
use maki_agent::permissions::TaggedAnswer;
use maki_agent::tools::test_support::mock_tool;
use maki_agent::tools::{
    BoxFuture, DescriptionContext, ExecFuture, HeaderFuture, HeaderResult, MovedCall, ParseError,
    PermissionScopes, QUESTION_TOOL_NAME, Tool, ToolAudience, ToolContext, ToolExecResult,
    ToolInvocation, ToolRegistry, ToolSource,
};
use maki_agent::{
    AgentEvent, AgentInput, AgentMode, BackgroundNotice, Delivery, Envelope, EventSender,
    InputSource, SessionControl, SessionDefaults, SessionMailbox, SessionStub, SharedBuf,
    SnapshotLine, SubagentInfo, TaskEnd, TaskHome, TaskLabel, ToolDoneEvent, ToolOutput,
};
use maki_config::ToolKey;
use maki_providers::{RequestOptions, ThinkingConfig};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc::unbounded_channel;
use tokio::time::sleep;

pub(super) const GUARDED_TOOL: &str = "guarded";
pub(super) const DELEGATE_TOOL: &str = "delegate";
pub(super) const HOLD_TOOL: &str = "hold";
pub(super) const LIVE_TOOL: &str = "live";
pub(super) const DETACHED_TOOL: &str = "detached";
/// How a detached call ends, a [`DetachedEnd`].
pub(super) const END_FIELD: &str = "end";
pub(super) const OUTLIVE_TOOL: &str = "outlive";
pub(super) const INQUIRE_TOOL: &str = "inquire";
pub(super) const MESSAGE_TOOL: &str = "message";
/// What an outliving subagent runs under, an [`Outliving`].
pub(super) const UNDER_FIELD: &str = "under";
/// What the model gets as a detached call moves.
pub(super) const DETACHED_RECEIPT: &str = "moved to the background";
/// What a detached call answers when nothing stops it.
pub(super) const DETACHED_RAN: &str = "finished in the background";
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
const DETACHED_DESCRIPTION: &str = "Works in the background.";
const OUTLIVE_DESCRIPTION: &str = "Opens a subagent that outlives the run.";
const INQUIRE_DESCRIPTION: &str = "Asks the user from the background once it gets a message.";
const MESSAGE_DESCRIPTION: &str = "Messages the work in the background.";
const MESSAGE: &str = "go on";
const MESSAGED: &str = "messaged";
const NOBODY_TO_MESSAGE: &str = "no work waits for a message";
const INQUIRY: &str = "Which color?";
const NO_QUESTIONS: &str = "the session asks no questions";
/// Names no call of the model's, as the id of such a session does.
const OUTLIVING_SUBAGENT: &str = "session-outliving";
const OPENED: &str = "opened";
/// How long a detached call works, on the paused clock the suite runs on, so
/// its run ends first.
const DETACHED_WORK: Duration = Duration::from_secs(1);
const NOT_A_MODEL_CALL: &str = "only a model's call in a session can move";
/// Before each line of a live call, on the paused clock the suite runs on.
const LIVE_LINE_GAP: Duration = Duration::from_secs(1);
/// A hundred lines a second, like a `bash` that compiles.
pub const CHATTY_LINE_GAP: Duration = Duration::from_millis(10);
const CHATTY_LINE: &str = "line";
const REGISTER_FAILED: &str = "the suite's tools must register";

pub(super) fn registry() -> Arc<ToolRegistry> {
    let registry = ToolRegistry::new();
    let of = |plugin: &str| ToolSource {
        plugin: Arc::from(plugin),
    };
    let waiting = Waiting::default();
    let tools: [Arc<dyn Tool>; 8] = [
        Arc::new(Guarded),
        Arc::new(Delegate),
        Arc::new(Hold),
        Arc::new(Live),
        Arc::new(Detached),
        Arc::new(Outlive(waiting.clone())),
        Arc::new(Inquire(waiting.clone())),
        Arc::new(Message(waiting)),
    ];
    let tools = tools.map(|tool| (tool, PLUGIN));
    // The host answers in place of the tool of that plugin alone.
    let question = mock_tool(QUESTION_TOOL_NAME, ToolAudience::MAIN);
    for (tool, plugin) in tools.into_iter().chain([(question, QUESTION_TOOL_NAME)]) {
        registry.register(tool, of(plugin)).expect(REGISTER_FAILED);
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
                event: subagent_ask(),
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

fn subagent_ask() -> AgentEvent {
    AgentEvent::PermissionRequest {
        id: SUBAGENT_CALL.into(),
        tool: ToolKey::native(GUARDED_TOOL),
        scopes: vec![SUBAGENT_SCOPE.into()],
        reason: None,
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
    let (control, slot) = open_session(ctx, &call);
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DetachedEnd {
    #[default]
    Finished,
    /// As `Finished`, and its plugin asks to compact the session first.
    FinishedAndCompacts,
    /// Works until it is stopped.
    Stopped,
    /// Its work dies without a result.
    Lost,
    /// As `Lost`, ahead of the receipt, as when the plugin host dies while
    /// the call moves.
    LostAsItMoves,
}

/// Moves to the background at once and ends there as its input asks. No plugin
/// host runs here, so it stands in for the plugins' registry: it holds the
/// call's trigger, tells the host of the end and settles the receipt.
struct Detached;

struct DetachedCall {
    end: DetachedEnd,
}

impl Tool for Detached {
    fn name(&self) -> &str {
        DETACHED_TOOL
    }

    fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
        DETACHED_DESCRIPTION.into()
    }

    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {END_FIELD: {"type": "string"}}})
    }

    fn parse(&self, input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        let end = DetachedEnd::deserialize(&input[END_FIELD]).unwrap_or_default();
        Ok(Box::new(DetachedCall { end }))
    }
}

impl ToolInvocation for DetachedCall {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(DETACHED_TOOL.into()))
    }

    fn execute<'a>(self: Box<Self>, ctx: &'a ToolContext) -> ExecFuture<'a> {
        let moved = detach(ctx, self.end)
            .unwrap_or_else(|| ToolExecResult::from(Err(NOT_A_MODEL_CALL.to_owned())));
        Box::pin(ready(moved))
    }
}

/// Where a detached call says how it ended.
struct Receipt {
    id: String,
    events: EventSender,
    mailbox: SessionMailbox,
    compacts: bool,
}

impl Receipt {
    fn settle(self, end: TaskEnd, done: Option<ToolDoneEvent>) {
        let Self {
            id,
            events,
            mailbox,
            compacts,
        } = self;
        let answer = done.as_ref().map(|done| done.output.as_text());
        let ended = AgentEvent::MovedCallEnded {
            id: id.clone(),
            end,
            done: done.map(Box::new),
        };
        match end {
            TaskEnd::Lost => {
                events.try_send(ended);
                mailbox.lose(&id, &TaskLabel::new(DETACHED_TOOL, None));
            }
            _ => {
                if compacts {
                    let _ = SessionMailbox::request_compact(mailbox.session_id(), None);
                }
                // One the user stopped wakes nobody, as for a plugin.
                let notice = answer.map(|text| BackgroundNotice {
                    text,
                    display: Some(DETACHED_TOOL),
                    wake: end != TaskEnd::Cancelled,
                    end,
                    markdown: false,
                });
                mailbox.settle_telling(&id, notice, || events.try_send(ended));
            }
        }
    }
}

/// `None` outside a session's model call, which has nowhere to move from.
fn detach(ctx: &ToolContext, end: DetachedEnd) -> Option<ToolExecResult> {
    let cancel = ctx.call.as_ref()?.cancel().clone();
    let work = async move {
        match end {
            DetachedEnd::Finished | DetachedEnd::FinishedAndCompacts => {
                sleep(DETACHED_WORK).await;
                Some(ToolExecResult::from(Ok(ToolOutput::Plain(
                    DETACHED_RAN.into(),
                ))))
            }
            DetachedEnd::Stopped => {
                cancel.cancelled().await;
                Some(ToolExecResult::from(Err(STOPPED.to_owned())))
            }
            DetachedEnd::Lost => {
                sleep(DETACHED_WORK).await;
                None
            }
            DetachedEnd::LostAsItMoves => None,
        }
    };
    move_call(ctx, work, end)
}

/// Moves the call to the background, where `work` goes on. `None` as for
/// [`detach`].
fn move_call(
    ctx: &ToolContext,
    work: impl Future<Output = Option<ToolExecResult>> + Send + 'static,
    end: DetachedEnd,
) -> Option<ToolExecResult> {
    let call = ctx.call.as_ref()?;
    let mailbox = ctx.mailbox.clone()?;
    let home = TaskHome {
        chat: ctx.session_id.as_ref()?.id(),
        id: call.id().to_owned(),
        plugin: Arc::from(PLUGIN),
    };
    let trigger = call.move_to(home).ok()?;
    mailbox.track(call.id());
    let receipt = Receipt {
        id: call.id().to_owned(),
        events: ctx.event_tx.clone(),
        mailbox,
        compacts: end == DetachedEnd::FinishedAndCompacts,
    };
    let mut unsettled = Some(receipt);
    if end == DetachedEnd::LostAsItMoves
        && let Some(receipt) = unsettled.take()
    {
        receipt.settle(TaskEnd::Lost, None);
    }
    let land = move |done: Option<ToolDoneEvent>| {
        let end = match &done {
            None => TaskEnd::Lost,
            Some(_) if trigger.is_cancelled() => TaskEnd::Cancelled,
            Some(_) => TaskEnd::Finished,
        };
        if let Some(receipt) = unsettled {
            receipt.settle(end, done);
        }
    };
    Some(ToolExecResult {
        moved: Some(MovedCall {
            result: Box::pin(work),
            land: Box::new(land),
        }),
        ..ToolExecResult::from(Ok(ToolOutput::Plain(DETACHED_RECEIPT.into())))
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outliving {
    /// As a plugin opens one by chat session id. The call ends with its run.
    #[default]
    PluginSession,
    /// Its call is its own `task`, which moves to the background.
    Task,
    /// Nested in its call, which moves to the background.
    Nested,
}

/// Opens a stand-in subagent that waits for its stop after the call's run
/// ended, when only its control still reaches it. A message makes it ask for
/// permission, and it says the answer it got.
struct Outlive(Waiting);

struct OutliveCall {
    under: Outliving,
    waiting: Waiting,
}

/// The inbox of the session's background work, which the model messages
/// without a plugin host's registry to find it in.
type Waiting = Arc<OnceLock<Weak<SessionControl>>>;

impl Tool for Outlive {
    fn name(&self) -> &str {
        OUTLIVE_TOOL
    }

    fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
        OUTLIVE_DESCRIPTION.into()
    }

    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {UNDER_FIELD: {"type": "string"}}})
    }

    fn parse(&self, input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        let under = Outliving::deserialize(&input[UNDER_FIELD]).unwrap_or_default();
        let waiting = Arc::clone(&self.0);
        Ok(Box::new(OutliveCall { under, waiting }))
    }
}

impl ToolInvocation for OutliveCall {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(OUTLIVE_TOOL.into()))
    }

    fn execute<'a>(self: Box<Self>, ctx: &'a ToolContext) -> ExecFuture<'a> {
        let _ = self.waiting.set(open_outliving(ctx, self.under));
        let result = match self.under {
            Outliving::PluginSession => ToolExecResult::from(Ok(ToolOutput::Plain(OPENED.into()))),
            Outliving::Task | Outliving::Nested => detach(ctx, DetachedEnd::Stopped)
                .unwrap_or_else(|| ToolExecResult::from(Err(NOT_A_MODEL_CALL.to_owned()))),
        };
        Box::pin(ready(result))
    }
}

/// Opens a session under the call as `maki.agent.session` does, where a stop of
/// the call and one by its own `id` find it.
fn open_session(ctx: &ToolContext, id: &str) -> (Arc<SessionControl>, CancelSlot) {
    let control = Arc::new(SessionControl::new(&ctx.cancel));
    let slot = ctx
        .subagent_cancels
        .insert_handle(id.to_owned(), control.handle());
    if let Some(call) = &ctx.call {
        call.add_session(SessionStub {
            ui_id: id.to_owned(),
            plugin: Arc::from(PLUGIN),
            name: SUBAGENT_NAME.into(),
            control: Arc::clone(&control),
        });
    }
    (control, slot)
}

/// One under a call is also stopped by the run's cancel map until the run
/// ends, and names that call. Closes its stream once it is stopped. Cases open
/// it in the session's first run, whose id a plugin's own session can speak
/// under whenever it opens. Returns its inbox.
fn open_outliving(ctx: &ToolContext, under: Outliving) -> Weak<SessionControl> {
    let call = ctx.tool_use_id.clone();
    let id = match under {
        Outliving::Task => call.clone().unwrap_or_default(),
        Outliving::PluginSession | Outliving::Nested => OUTLIVING_SUBAGENT.to_owned(),
    };
    let control = match under {
        Outliving::PluginSession => Arc::default(),
        Outliving::Task | Outliving::Nested => {
            let (control, _) = open_session(ctx, &id);
            control
        }
    };
    let stop = control.token();
    let inbox = Arc::clone(&control);
    let waiting = Arc::downgrade(&control);
    let (answer_tx, mut answers) = unbounded_channel();
    let info = SubagentInfo {
        parent_tool_use_id: id,
        name: SUBAGENT_NAME.into(),
        prompt: None,
        model: None,
        opts: None,
        answer_tx: Some(answer_tx),
        control,
        parent_call: call.filter(|_| under == Outliving::Nested),
        plugin: Some(Arc::from(PLUGIN)),
    };
    let events = ctx.event_tx.clone();
    let say = move |event| {
        let _ = events.send_envelope(Envelope {
            event,
            subagent: Some(info.clone()),
            run_id: events.run_id(),
        });
    };
    say(AgentEvent::SubagentOpened);
    tokio::spawn(async move {
        let asks = async {
            loop {
                inbox.wait_nonempty().await;
                inbox.remove(0);
                say(subagent_ask());
                let Some(raw) = answers.recv().await else {
                    return;
                };
                let answer = TaggedAnswer::decode(&raw)
                    .map_or_else(|| NO_ANSWER.to_owned(), |tagged| tagged.answer.encode());
                say(AgentEvent::TextDelta { text: answer });
            }
        };
        let _ = stop.race(asks).await;
        say(AgentEvent::StreamClosed);
    });
    waiting
}

/// Moves to the background, asks the user a question there once it gets a
/// message, as a `batch` does for its `question` child, and ends with the
/// answer.
struct Inquire(Waiting);

struct InquireCall(Waiting);

impl Tool for Inquire {
    fn name(&self) -> &str {
        INQUIRE_TOOL
    }

    fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
        INQUIRE_DESCRIPTION.into()
    }

    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    fn parse(&self, _input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        Ok(Box::new(InquireCall(Arc::clone(&self.0))))
    }
}

impl ToolInvocation for InquireCall {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(INQUIRE_TOOL.into()))
    }

    fn execute<'a>(self: Box<Self>, ctx: &'a ToolContext) -> ExecFuture<'a> {
        let inbox = Arc::new(SessionControl::new(&ctx.cancel));
        let _ = self.0.set(Arc::downgrade(&inbox));
        let child = ToolContext {
            tool_use_id: None,
            ..ctx.clone()
        };
        let work = async move {
            let _ = child.cancel.race(inbox.wait_nonempty()).await;
            Some(ToolExecResult::from(inquire(child).await))
        };
        let moved = move_call(ctx, work, DetachedEnd::Finished)
            .unwrap_or_else(|| ToolExecResult::from(Err(NOT_A_MODEL_CALL.to_owned())));
        Box::pin(ready(moved))
    }
}

async fn inquire(ctx: ToolContext) -> Result<ToolOutput, String> {
    let question = ctx
        .local_tools
        .get(QUESTION_TOOL_NAME)
        .cloned()
        .ok_or(NO_QUESTIONS)?;
    let input = json!({"questions": [{"question": INQUIRY}]});
    let answer = (question.handler)(input, ctx).await?;
    Ok(ToolOutput::Plain(answer))
}

/// Messages the background work of the session, as `task_message` does.
struct Message(Waiting);

struct MessageCall(Waiting);

impl Tool for Message {
    fn name(&self) -> &str {
        MESSAGE_TOOL
    }

    fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
        MESSAGE_DESCRIPTION.into()
    }

    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    fn parse(&self, _input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        Ok(Box::new(MessageCall(Arc::clone(&self.0))))
    }
}

impl ToolInvocation for MessageCall {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(MESSAGE_TOOL.into()))
    }

    fn execute<'a>(self: Box<Self>, _ctx: &'a ToolContext) -> ExecFuture<'a> {
        let messaged = message(&self.0);
        Box::pin(ready(ToolExecResult::from(messaged)))
    }
}

fn message(waiting: &Waiting) -> Result<ToolOutput, String> {
    let inbox = waiting
        .get()
        .and_then(Weak::upgrade)
        .ok_or(NOBODY_TO_MESSAGE)?;
    let input = AgentInput::from_defaults(
        MESSAGE.into(),
        AgentMode::Build,
        Vec::new(),
        SessionDefaults::default(),
        InputSource::Plugin,
    );
    inbox
        .send(input, Delivery::NextTurn)
        .map_err(|reason| reason.to_string())?;
    Ok(ToolOutput::Plain(MESSAGED.into()))
}
