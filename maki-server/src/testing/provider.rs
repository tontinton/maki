//! A model that answers each request with the next scripted turn, in
//! process. A host's factory hands it to its sessions as their
//! [`Connector`], so nothing registers in the process and hosts in one
//! process never share a script.

use std::collections::VecDeque;
use std::future::{pending, ready};
use std::sync::{Arc, Mutex, PoisonError};

use maki_agent::headless::Connector;
use maki_providers::provider::{BoxFuture, Provider};
use maki_providers::{
    AgentError, ContentBlock, FactSources, Message, Model, ModelFamily, ModelInfo, ModelPricing,
    ModelTier, ProviderEvent, RequestOptions, Role, StopReason, StreamResponse, Timeouts,
    TokenUsage,
};
use maki_storage::id::SessionRef;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

const SLUG: &str = "scripted";
const MODEL_ID: &str = "scripted-model";
const CONTEXT_WINDOW: u32 = 200_000;
const MAX_OUTPUT_TOKENS: u32 = 8_192;
const INPUT_TOKENS: u64 = 120;
const OUTPUT_TOKENS: u64 = 30;
const SCRIPT_EXHAUSTED: &str = "the script has no turn left for this request";
const SYSTEM_CHANGED: &str = "system changed between requests";
const TOOLS_EDITED: &str = "tools were edited between requests";
const MESSAGES_EDITED: &str = "earlier messages were edited between requests";
/// A status the agent retries after.
const OVERLOADED: u16 = 529;
const OVERLOADED_MESSAGE: &str = "overloaded";
/// A status that a new login fixes.
const UNAUTHORIZED: u16 = 401;
const LOGIN_LAPSED: &str = "the token expired";

/// One answer to one model request. Text ends the turn, a tool call asks
/// for its result.
pub enum Turn {
    Text(&'static str),
    /// Streams the text, then hits the output limit.
    Cut(&'static str),
    Tool {
        id: &'static str,
        name: &'static str,
        input: Value,
    },
    /// Streams the text, then never answers, so a cancel lands mid-stream.
    Stall(&'static str),
    /// Refuses the request, so the run fails at once.
    Refuse(&'static str),
    /// Streams the text, then the model declines to go on.
    Decline(&'static str),
    /// Streams the text, then fails as an overloaded provider does, so the
    /// agent drops what streamed and retries with the next turn.
    Flake(&'static str),
    /// Refuses the request as one of a user whose login expired.
    LoginLapsed,
    /// Takes the agent down with it.
    Panic(&'static str),
}

impl Turn {
    pub fn tool(id: &'static str, name: &'static str, input: Value) -> Self {
        Self::Tool { id, name, input }
    }
}

/// What one model request carried.
struct Request {
    system: String,
    tools: Value,
    messages: Vec<Message>,
}

/// Clones share the script and the requests it answered.
#[derive(Clone)]
pub struct ScriptedProvider {
    turns: Arc<Mutex<VecDeque<Turn>>>,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl ScriptedProvider {
    pub fn new(turns: Vec<Turn>) -> Self {
        Self {
            turns: Arc::new(Mutex::new(VecDeque::from(turns))),
            requests: Arc::default(),
        }
    }

    /// The contract that keeps the prompt cache and every thinking block
    /// valid: from one request to the next, `system` stays the same, and
    /// `tools` and the messages only grow at the end.
    #[track_caller]
    pub fn assert_append_only(&self) {
        let requests = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
        for pair in requests.windows(2) {
            let (before, after) = (&pair[0], &pair[1]);
            assert_eq!(before.system, after.system, "{SYSTEM_CHANGED}");
            let grown = match (before.tools.as_array(), after.tools.as_array()) {
                (Some(before), Some(after)) => after.starts_with(before),
                _ => before.tools == after.tools,
            };
            assert!(grown, "{TOOLS_EDITED}");
            assert!(
                after.messages.starts_with(&before.messages),
                "{MESSAGES_EDITED}"
            );
        }
    }

    /// How many requests the model answered.
    pub fn requests(&self) -> usize {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Its one model, named by a slug no registry knows, so a session that
    /// went around its connector fails instead of reaching a real provider.
    pub fn model() -> Model {
        Model {
            id: MODEL_ID.into(),
            provider: Arc::from(SLUG),
            tier: ModelTier::Strong,
            family: ModelFamily::Claude,
            supports_tool_examples_override: None,
            thinking_override: None,
            supports_vision_override: None,
            supports_fast_override: None,
            pricing: ModelPricing::default(),
            subsidised_by: None,
            discovered_free: false,
            max_output_tokens: Some(MAX_OUTPUT_TOKENS),
            turn_output_tokens: None,
            context_window: CONTEXT_WINDOW,
            thinking_fields: None,
            sources: FactSources::default(),
        }
    }

    fn next_turn(&self) -> Option<Turn> {
        self.turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }
}

impl Provider for ScriptedProvider {
    fn stream_message<'a>(
        &'a self,
        _model: &'a Model,
        messages: &'a [Message],
        system: &'a str,
        tools: &'a Value,
        event_tx: &'a UnboundedSender<ProviderEvent>,
        _opts: RequestOptions,
        _session_id: Option<&'a SessionRef>,
    ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Request {
                system: system.to_owned(),
                tools: tools.clone(),
                messages: messages.to_vec(),
            });
        let turn = self.next_turn();
        Box::pin(async move {
            match turn {
                Some(Turn::Text(text)) => {
                    let _ = event_tx.send(ProviderEvent::TextDelta { text: text.into() });
                    Ok(response(
                        ContentBlock::Text { text: text.into() },
                        StopReason::EndTurn,
                    ))
                }
                Some(Turn::Cut(text)) => {
                    let _ = event_tx.send(ProviderEvent::TextDelta { text: text.into() });
                    Ok(response(
                        ContentBlock::Text { text: text.into() },
                        StopReason::MaxTokens,
                    ))
                }
                Some(Turn::Decline(text)) => {
                    let _ = event_tx.send(ProviderEvent::TextDelta { text: text.into() });
                    Ok(response(
                        ContentBlock::Text { text: text.into() },
                        StopReason::Refusal,
                    ))
                }
                Some(Turn::Tool { id, name, input }) => Ok(response(
                    ContentBlock::tool_use(id, name, input),
                    StopReason::ToolUse,
                )),
                Some(Turn::Stall(text)) => {
                    let _ = event_tx.send(ProviderEvent::TextDelta { text: text.into() });
                    pending().await
                }
                Some(Turn::Refuse(message)) => Err(AgentError::Config {
                    message: message.into(),
                }),
                Some(Turn::Flake(text)) => {
                    let _ = event_tx.send(ProviderEvent::TextDelta { text: text.into() });
                    Err(AgentError::api(OVERLOADED, OVERLOADED_MESSAGE))
                }
                Some(Turn::LoginLapsed) => Err(AgentError::api(UNAUTHORIZED, LOGIN_LAPSED)),
                Some(Turn::Panic(message)) => panic!("{message}"),
                None => Err(AgentError::Tool {
                    tool: SLUG.into(),
                    message: SCRIPT_EXHAUSTED.into(),
                }),
            }
        })
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
        Box::pin(ready(Ok(vec![ModelInfo::id_only(MODEL_ID.into())])))
    }
}

impl Connector for ScriptedProvider {
    fn connect<'a>(
        &'a self,
        _model: &'a mut Model,
        _timeouts: Timeouts,
    ) -> BoxFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
        let provider: Arc<dyn Provider> = Arc::new(self.clone());
        Box::pin(ready(Ok(provider)))
    }
}

fn response(block: ContentBlock, stop_reason: StopReason) -> StreamResponse {
    StreamResponse {
        message: Message {
            role: Role::Assistant,
            content: vec![block].into(),
            ..Message::default()
        },
        usage: TokenUsage {
            input: INPUT_TOKENS,
            output: OUTPUT_TOKENS,
            ..TokenUsage::default()
        },
        stop_reason: Some(stop_reason),
        ..StreamResponse::default()
    }
}
