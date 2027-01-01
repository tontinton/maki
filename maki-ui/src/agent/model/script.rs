//! The model and its replies, which only steps move.

use std::collections::{HashMap, HashSet};
use std::future::ready;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use maki_agent::headless::Connector;
use maki_agent::tools::{ToolRegistry, ToolSource};
use maki_providers::provider::{BoxFuture, Provider};
use maki_providers::{
    AgentError, ContentBlock, Message, Model, ModelInfo, ProviderEvent, RequestOptions, Role,
    StopReason, StreamResponse, Timeouts, TokenUsage,
};
use maki_server::testing::ScriptedStack;
use maki_server::testing::sessions::{Censor, Kind, WORK, Work, bill, call};
use maki_storage::id::{MakiId, SessionRef};
use serde_json::Value;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use super::desk::{CALL, REPLY};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A request an agent made, which waits for what a step has it answer.
struct Asked {
    nth: usize,
    session: Option<MakiId>,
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
    fn is_open(&self) -> bool {
        !self.has_ended && !self.tell.is_closed()
    }

    fn word(&mut self) -> String {
        let word = format!("{REPLY}{}.{} ", self.nth, self.said.len());
        self.said.push(word.clone());
        word
    }
}

/// What the sessions of a host run on: `script` is their model, and every call is [`Work`].
pub(super) fn stack(script: &Script, censor: &Censor) -> ScriptedStack {
    let registry = ToolRegistry::new();
    registry.set_agent_hook(censor.clone());
    let source = ToolSource {
        plugin: Arc::from(WORK),
    };
    let _ = registry.register(Arc::new(Work), source);
    ScriptedStack::with_registry(script.clone(), Arc::new(registry))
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
    /// Has the last request in flight say or end something. `false` with none.
    fn answer(&self, act: impl FnOnce(&mut Asked)) -> bool {
        let mut asked = lock(&self.asked);
        let mut newest_first = asked.iter_mut().rev();
        newest_first.find(|it| it.is_open()).map(act).is_some()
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

    /// Whether `word` is of a reply to `session` in this process, or a call of one.
    pub(super) fn is_of(&self, session: MakiId, word: &str) -> bool {
        let nth = word.strip_prefix([REPLY, CALL]);
        let nth = nth.and_then(|nth| nth.split('.').next()?.parse().ok());
        let asked = lock(&self.asked);
        let mut asked = asked.iter();
        asked.any(|it| Some(it.nth) == nth && it.session == Some(session))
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
                let id = format!("{CALL}{}", asked.nth);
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
                    content: content.into(),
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
                    session: session.map(SessionRef::id),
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
