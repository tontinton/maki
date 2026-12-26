//! The model and its replies, which only steps move.

use std::collections::{HashMap, HashSet};
use std::future::ready;
use std::mem;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use maki_agent::agent::{AgentCall, AgentHook, AgentSlot};
use maki_agent::headless::Connector;
use maki_agent::tools::BoxFuture as ToolFuture;
use maki_agent::tools::hook::Verdict;
use maki_providers::provider::{BoxFuture, Provider};
use maki_providers::{
    AgentError, ContentBlock, Message, Model, ModelInfo, ProviderEvent, RequestOptions, Role,
    StopReason, StreamResponse, Timeouts, TokenUsage,
};
use maki_server::testing::sessions::{Kind, WORK, bill, call};
use maki_storage::id::{MakiId, SessionRef};
use serde_json::Value;
use tokio::sync::Notify;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

/// The field of a prompt a layer reads.
const PROMPT_TEXT: &str = "text";
const CENSORED: &str = "a plugin says no to:";

/// A plugin that drops the next prompt a run takes, or thinks it over, each time a step
/// tells it to.
#[derive(Clone, Default)]
pub(super) struct Censor(Arc<Mutex<Censored>>, Arc<Notify>);

#[derive(Default)]
struct Censored {
    is_armed: bool,
    is_slow: bool,
    /// It has yet to answer, or its run was cut before it did.
    is_thinking: bool,
    dropped: HashSet<String>,
}

impl Censor {
    pub(super) fn arm(&self) {
        lock(&self.0).is_armed = true;
    }

    pub(super) fn slow_down(&self) {
        lock(&self.0).is_slow = true;
    }

    /// It lets pass what it thinks over.
    pub(super) fn decide(&self) {
        let mut censored = lock(&self.0);
        censored.is_slow = false;
        censored.is_thinking = false;
        self.1.notify_waiters();
    }

    /// The agent dropped a prompt for that `reason`. A run that is cut meanwhile heeds
    /// nobody.
    pub(super) fn is_heeded(&self, reason: &str) {
        let dropped = reason.strip_prefix(CENSORED).map(str::to_owned);
        lock(&self.0).dropped.extend(dropped);
    }

    /// The tab sent `text` again.
    pub(super) fn forgets(&self, text: &str) {
        lock(&self.0).dropped.remove(text);
    }

    pub(super) fn dropped(&self) -> HashSet<String> {
        lock(&self.0).dropped.clone()
    }
}

impl AgentHook for Censor {
    fn wraps(&self, slot: AgentSlot) -> bool {
        let censored = lock(&self.0);
        let is_asked = censored.is_armed || censored.is_slow || censored.is_thinking;
        slot == AgentSlot::UserMessage && is_asked
    }

    fn answer_grace(&self) -> Duration {
        Duration::ZERO
    }

    fn run<'a>(
        &'a self,
        _slot: AgentSlot,
        value: Value,
        call: &'a AgentCall<'a>,
        _deadline: Instant,
    ) -> ToolFuture<'a, Verdict> {
        let mut censored = lock(&self.0);
        let is_slow = mem::take(&mut censored.is_slow);
        censored.is_thinking = is_slow && !call.cancel.is_cancelled();
        if censored.is_thinking {
            let decided = self.1.notified();
            return Box::pin(async move {
                decided.await;
                Verdict::Unchanged
            });
        }
        if !mem::take(&mut censored.is_armed) {
            return Box::pin(ready(Verdict::Unchanged));
        }
        let text = value[PROMPT_TEXT].as_str().unwrap_or_default();
        Box::pin(ready(Verdict::Denied(format!("{CENSORED}{text}"))))
    }
}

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
pub(super) struct Script {
    asked: Arc<Mutex<Vec<Asked>>>,
    /// The requests of the processes before.
    earlier: usize,
    /// Each turn it answered, by the session that asked.
    billed: Arc<Mutex<HashMap<MakiId, Vec<TokenUsage>>>>,
}

impl Script {
    /// Has the request in flight say or end something. `false` with none.
    fn answer(&self, act: impl FnOnce(&mut Asked)) -> bool {
        let mut asked = lock(&self.asked);
        let Some(asked) = asked
            .last_mut()
            .filter(|it| !it.has_ended && !it.tell.is_closed())
        else {
            return false;
        };
        act(asked);
        true
    }

    /// The agents of the last process go on with theirs, which no step moves any more.
    pub(super) fn of_the_next_process(&self) -> Self {
        Self {
            earlier: self.earlier + lock(&self.asked).len(),
            ..Self::default()
        }
    }

    pub(super) fn billed(&self, session: MakiId) -> Vec<TokenUsage> {
        lock(&self.billed)
            .get(&session)
            .cloned()
            .unwrap_or_default()
    }

    /// What every request said, and the word its last would say next.
    pub(super) fn words(&self) -> Vec<String> {
        let asked = lock(&self.asked);
        let words = asked
            .iter()
            .flat_map(|it| (0..=it.said.len()).map(|word| format!("r{}.{word}", it.nth)));
        words.collect()
    }

    /// The words of the replies a retry said anew.
    pub(super) fn voided(&self) -> HashSet<String> {
        let asked = lock(&self.asked);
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

    pub(super) fn end(&self, kind: Option<Kind>) -> bool {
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
            let stop_reason = if kind.is_some() {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            };
            if let Some(kind) = kind {
                let id = format!("c{}", asked.nth);
                let start = ProviderEvent::ToolUseStart {
                    id: id.clone(),
                    name: WORK.into(),
                };
                let _ = asked.tell.send(Tell::Event(start));
                content.push(call(id, kind));
            }
            asked.has_ended = true;
            let _ = asked.tell.send(Tell::End(Box::new(Ok(StreamResponse {
                message: Message {
                    role: Role::Assistant,
                    content,
                    ..Message::default()
                },
                usage: bill(),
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
        session: Option<&'a SessionRef>,
    ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
        Box::pin(async move {
            let (tell, mut told) = unbounded_channel();
            let at = {
                let mut asked = lock(&self.asked);
                let at = asked.len();
                asked.push(Asked {
                    nth: self.earlier + at + 1,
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
                        lock(&self.asked)[at].is_void = is_void;
                        if let (Some(session), Ok(answer)) = (session, &*ended) {
                            let mut billed = lock(&self.billed);
                            let billed = billed.entry(session.id()).or_default();
                            billed.push(answer.usage);
                        }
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
