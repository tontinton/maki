//! The model, its replies and the work of its calls, which only steps move.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashSet;
use std::future::ready;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use futures::FutureExt;
use maki_agent::headless::Connector;
use maki_agent::tools::{
    DescriptionContext, ExecFuture, HeaderFuture, HeaderResult, MovedCall, ParseError, Tool,
    ToolContext, ToolExecResult, ToolInvocation,
};
use maki_agent::{
    AgentEvent, BackgroundNotice, CancelToken, TaskEnd, TaskHome, ToolDoneEvent, ToolOutput,
};
use maki_providers::provider::{BoxFuture, Provider};
use maki_providers::{
    AgentError, ContentBlock, Message, Model, ModelInfo, ProviderEvent, RequestOptions, Role,
    StopReason, StreamResponse, Timeouts, TokenUsage,
};
use maki_storage::id::SessionRef;
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;

use super::pick;

pub(super) const TOOL: &str = "model_probe";
pub(super) const PLUGIN: &str = "model-probe";
const WORK_FIELD: &str = "work";
const RECEIPT: &str = "moved to the background";
const STOPPED: &str = "stopped";
const WORKED: &str = "worked";
const CONTEXT_TOKENS: u64 = 1_000;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A request the agent made, which waits for what a step has it answer.
struct Asked {
    nth: usize,
    /// The agent read an error it retries, so the next attempt says the reply
    /// anew. One cut before that keeps what it said.
    is_void: bool,
    has_ended: bool,
    said: Vec<String>,
    tell: UnboundedSender<Tell>,
}

enum Tell {
    Event(ProviderEvent),
    End(Box<Result<StreamResponse, AgentError>>),
}

impl Asked {
    fn word(&mut self) -> String {
        let word = format!("r{}.{} ", self.nth, self.said.len());
        self.said.push(word.clone());
        word
    }
}

/// The model. Each reply says words no other does.
#[derive(Clone, Default)]
pub(super) struct Script(Arc<Mutex<Vec<Asked>>>);

impl Script {
    /// Has the request in flight say or end something. `false` with none.
    fn answer(&self, act: impl FnOnce(&mut Asked)) -> bool {
        let mut asked = lock(&self.0);
        let Some(asked) = asked
            .last_mut()
            .filter(|it| !it.has_ended && !it.tell.is_closed())
        else {
            return false;
        };
        act(asked);
        true
    }

    /// What every request said, and the word its last would say next.
    pub(super) fn words(&self) -> Vec<String> {
        let asked = lock(&self.0);
        let words = asked
            .iter()
            .flat_map(|it| (0..=it.said.len()).map(|word| format!("r{}.{word}", it.nth)));
        words.collect()
    }

    /// The words of the replies a retry said anew.
    pub(super) fn voided(&self) -> HashSet<String> {
        let asked = lock(&self.0);
        let void = asked.iter().filter(|it| it.is_void);
        void.flat_map(|it| &it.said)
            .map(|word| word.trim().to_owned())
            .collect()
    }

    pub(super) fn say(&self) -> bool {
        self.answer(|asked| {
            let text = asked.word();
            let _ = asked
                .tell
                .send(Tell::Event(ProviderEvent::TextDelta { text }));
        })
    }

    pub(super) fn end(&self, call: Option<Work>) -> bool {
        self.answer(|asked| {
            if asked.said.is_empty() {
                let text = asked.word();
                let _ = asked
                    .tell
                    .send(Tell::Event(ProviderEvent::TextDelta { text }));
            }
            let mut content = vec![ContentBlock::Text {
                text: asked.said.concat(),
            }];
            let stop_reason = if call.is_some() {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            };
            if let Some(work) = call {
                let id = format!("c{}", asked.nth);
                let start = ProviderEvent::ToolUseStart {
                    id: id.clone(),
                    name: TOOL.into(),
                };
                let _ = asked.tell.send(Tell::Event(start));
                let input = json!({ WORK_FIELD: work == Work::Moved });
                content.push(ContentBlock::tool_use(id, TOOL, input));
            }
            asked.has_ended = true;
            let _ = asked.tell.send(Tell::End(Box::new(Ok(StreamResponse {
                message: Message {
                    role: Role::Assistant,
                    content,
                    ..Message::default()
                },
                usage: TokenUsage {
                    input: CONTEXT_TOKENS,
                    ..TokenUsage::default()
                },
                stop_reason: Some(stop_reason),
                ..StreamResponse::default()
            }))));
        })
    }

    pub(super) fn fail(&self, error: AgentError) -> bool {
        self.answer(|asked| {
            asked.has_ended = true;
            let _ = asked.tell.send(Tell::End(Box::new(Err(error))));
        })
    }
}

impl Provider for Script {
    fn stream_message<'a>(
        &'a self,
        _model: &'a Model,
        _messages: &'a [Message],
        _system: &'a str,
        _tools: &'a Value,
        event_tx: &'a UnboundedSender<ProviderEvent>,
        _opts: RequestOptions,
        _session_id: Option<&'a SessionRef>,
    ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
        Box::pin(async move {
            let (tell, mut told) = unbounded_channel();
            let at = {
                let mut asked = lock(&self.0);
                let at = asked.len();
                asked.push(Asked {
                    nth: at + 1,
                    is_void: false,
                    has_ended: false,
                    said: Vec::new(),
                    tell,
                });
                at
            };
            loop {
                match told.recv().await {
                    Some(Tell::Event(event)) => {
                        let _ = event_tx.send(event);
                    }
                    Some(Tell::End(ended)) => {
                        let is_void = ended.as_ref().as_ref().is_err_and(AgentError::is_retryable);
                        lock(&self.0)[at].is_void = is_void;
                        return *ended;
                    }
                    None => return Err(AgentError::Channel),
                }
            }
        })
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
        Box::pin(ready(Ok(Vec::new())))
    }
}

impl Connector for Script {
    fn connect<'a>(
        &'a self,
        _model: &'a mut Model,
        _timeouts: Timeouts,
    ) -> BoxFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
        Box::pin(ready(Ok(Arc::new(self.clone()) as Arc<dyn Provider>)))
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Work {
    Held,
    Moved,
}

thread_local! {
    /// The work of the calls in flight, oldest first. A world is one thread.
    static WORKING: RefCell<Vec<oneshot::Sender<()>>> = const { RefCell::new(Vec::new()) };
}

fn begin_work() -> oneshot::Receiver<()> {
    let (done, ended) = oneshot::channel();
    WORKING.with_borrow_mut(|working| working.push(done));
    ended
}

/// A world starts with none of the one before.
pub(super) fn forget_work() {
    WORKING.take();
}

pub(super) fn end_work(nth: u8) -> bool {
    WORKING.with_borrow_mut(|working| {
        working.retain(|done| !done.is_closed());
        let Some(at) = pick(nth, working.len()) else {
            return false;
        };
        working.remove(at).send(()).is_ok()
    })
}

/// Works until a step ends it, on the turn or in the background. No plugin
/// host runs here, so it settles its receipt as that would.
pub(super) struct Probe;

struct ProbeCall(Work);

impl Tool for Probe {
    fn name(&self) -> &str {
        TOOL
    }

    fn description(&self, _ctx: &DescriptionContext) -> Cow<'_, str> {
        TOOL.into()
    }

    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {WORK_FIELD: {"type": "boolean"}}})
    }

    fn parse(&self, input: &Value) -> Result<Box<dyn ToolInvocation>, ParseError> {
        let moves = input[WORK_FIELD].as_bool().unwrap_or_default();
        let work = if moves { Work::Moved } else { Work::Held };
        Ok(Box::new(ProbeCall(work)))
    }
}

async fn work_until(cancel: CancelToken, ended: oneshot::Receiver<()>) -> ToolExecResult {
    let output = match cancel.race(ended).await {
        Ok(_) => Ok(ToolOutput::Plain(WORKED.into())),
        Err(_) => Err(STOPPED.to_owned()),
    };
    ToolExecResult::from(output)
}

impl ToolInvocation for ProbeCall {
    fn start_header(&self) -> HeaderFuture {
        HeaderFuture::Ready(HeaderResult::plain(TOOL.into()))
    }

    fn execute<'a>(self: Box<Self>, ctx: &'a ToolContext) -> ExecFuture<'a> {
        let work = begin_work();
        let moved = (self.0 == Work::Moved).then(|| move_call(ctx)).flatten();
        Box::pin(async move {
            match moved {
                Some(moves) => moves(work),
                None => work_until(ctx.cancel.clone(), work).await,
            }
        })
    }
}

/// Moves the call of `ctx` to the background, for the work it goes on with.
fn move_call(
    ctx: &ToolContext,
) -> Option<impl FnOnce(oneshot::Receiver<()>) -> ToolExecResult + use<>> {
    let call = ctx.call.as_ref()?;
    let mailbox = ctx.mailbox.clone()?;
    let id = call.id().to_owned();
    let home = TaskHome {
        chat: ctx.session_id.as_ref()?.id(),
        id: id.clone(),
        plugin: Arc::from(PLUGIN),
    };
    let trigger = call.move_to(home).ok()?;
    mailbox.track(&id);
    let cancel = call.cancel().clone();
    let events = ctx.event_tx.clone();
    let land = move |done: Option<ToolDoneEvent>| {
        let end = if trigger.is_cancelled() {
            TaskEnd::Cancelled
        } else {
            TaskEnd::Finished
        };
        events.try_send(AgentEvent::MovedCallEnded {
            id: id.clone(),
            end,
            done: done.map(Box::new),
        });
        let notice = BackgroundNotice {
            text: WORKED.into(),
            display: None,
            wake: end == TaskEnd::Finished,
            end,
            markdown: false,
        };
        mailbox.settle(&id, Some(notice));
    };
    Some(move |work| ToolExecResult {
        moved: Some(MovedCall {
            result: Box::pin(work_until(cancel, work).map(Some)),
            land: Box::new(land),
        }),
        ..ToolExecResult::from(Ok(ToolOutput::Plain(RECEIPT.into())))
    })
}
