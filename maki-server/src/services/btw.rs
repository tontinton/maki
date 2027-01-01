//! A side question (`/btw`): one request on the session's model and
//! transcript, answered outside the transcript.

use std::sync::Arc;

use maki_agent::{HistorySnapshot, UNAVAILABLE_RESULT, close_dangling_tool_calls, unbind_thinking};
use maki_protocol::{BtwUpdate, ChunkKind};
use maki_providers::provider::Provider;
use maki_providers::{Message, Model, ProviderEvent, RequestOptions};
use maki_storage::id::SessionRef;
use maki_storage::sessions::SessionTools;
use serde_json::Value;
use tokio::sync::mpsc::unbounded_channel;

const BTW_REMINDER: &str = "<system-reminder>\nThis is a side question. Answer it directly in a \
single response.\n- You have NO tools: you cannot read files, run commands, or take any action.\n\
- One-off response: there are no follow-up turns.\n- Answer ONLY from the existing conversation \
context.\n- Never say \"Let me...\", \"I'll now...\", or promise any action.\n- If you don't know, \
say so; do not offer to look it up.\n</system-reminder>";

const BTW_FALLBACK_SYSTEM: &str = "You are a helpful coding assistant. Answer concisely \
from the conversation context.";

const NO_TOOLS: Value = Value::Array(Vec::new());

/// The reminder leads so the model treats the question as a quick aside, not a task to act on.
fn btw_question(question: &str) -> Message {
    Message::user(format!("{BTW_REMINDER}\n\n{question}"))
}

/// The tools ride along only for the cache, and the reminder keeps the model off
/// them. When it reaches for one anyway, say so instead of showing half an answer.
fn reached_for_tool(name: &str) -> String {
    format!(
        "The model tried to call `{name}`, but a side question has no tools. Ask it another way, \
         or send it as a normal message."
    )
}

pub(crate) struct BtwRequest {
    provider: Arc<dyn Provider>,
    model: Model,
    system: String,
    tools: Arc<Value>,
    messages: Vec<Message>,
    opts: RequestOptions,
    session_id: SessionRef,
}

impl BtwRequest {
    /// Deep-copies the transcript, megabytes on a long session, so callers
    /// build it on the blocking pool.
    pub(crate) fn new(
        snapshot: Option<&HistorySnapshot>,
        question: &str,
        provider: Arc<dyn Provider>,
        model: Model,
        session_opts: RequestOptions,
        session_id: SessionRef,
    ) -> Self {
        // The mirror is verbatim, so mid-turn it can end on an open tool call.
        // Providers reject that, so close them off on our own copy.
        let mut messages = snapshot
            .map(|s| Vec::clone(&s.messages))
            .unwrap_or_default();
        close_dangling_tool_calls(&mut messages, UNAVAILABLE_RESULT);
        messages.push(btw_question(question));
        // The session's own prompt, so the side question reads the transcript
        // under the instructions it was written under.
        let system = snapshot
            .and_then(|s| s.frame.as_ref())
            .and_then(|f| f.prefix())
            .unwrap_or(BTW_FALLBACK_SYSTEM)
            .to_owned();
        // Anthropic keys its cache on tools, system, then messages under one
        // thinking setting, so the request repeats the session's tools and
        // thinking (`tool_choice: none` would void it). A resumed session has
        // no wire before its first run, and a switched model has no cache to
        // hit and may reject the old wire. Either way the transcript's
        // thinking signatures are bound to a prefix this request cannot
        // rebuild. With thinking off the API would ignore them, but some
        // models cannot turn it off, so the signatures go and the reasoning
        // text stays.
        let fitted = snapshot
            .and_then(|s| s.tools.as_ref())
            .filter(|tools| tools.model == model.spec());
        let (tools, opts) = match fitted {
            Some(SessionTools { wire, .. }) => (Arc::clone(wire), session_opts),
            None => {
                unbind_thinking(&mut messages);
                (Arc::new(NO_TOOLS), RequestOptions::default())
            }
        };
        Self {
            opts: opts.clamped(&model),
            provider,
            model,
            system,
            tools,
            messages,
            session_id,
        }
    }

    /// Reports each update to `update`, which says `false` once nobody
    /// listens. The request stops then instead of streaming for nobody.
    pub(crate) async fn run(self, mut update: impl FnMut(BtwUpdate) -> bool) {
        let (event_tx, mut event_rx) = unbounded_channel();
        let messages = maki_providers::adapt_images_for_model(&self.model, &self.messages).await;

        // The pinned future outlives the stream, so the sender is dropped by
        // hand or `forward` never sees the channel close.
        let stream = async {
            let result = self
                .provider
                .stream_message(
                    &self.model,
                    &messages,
                    &self.system,
                    &self.tools,
                    &event_tx,
                    self.opts,
                    Some(&self.session_id),
                )
                .await;
            drop(event_tx);
            result
        };

        // False when it stopped early, on a tool call or with nobody
        // listening, so the stream's outcome is not reported.
        let forward = async {
            while let Some(event) = event_rx.recv().await {
                let (kind, delta) = match event {
                    ProviderEvent::TextDelta { text } => (ChunkKind::Text, text),
                    ProviderEvent::ThinkingDelta { text } => (ChunkKind::Thinking, text),
                    ProviderEvent::ToolUseStart { name, .. } => {
                        update(BtwUpdate::Failed {
                            message: reached_for_tool(&name),
                        });
                        return false;
                    }
                    ProviderEvent::ProgressUpdate { .. }
                    | ProviderEvent::PromptProgress { .. }
                    | ProviderEvent::PromptUsage { .. } => continue,
                };
                if !update(BtwUpdate::Chunk { kind, delta }) {
                    return false;
                }
            }
            true
        };

        // The channel only closes once `stream` is done, so `forward` ending
        // first means it stopped early, and returning cancels the request.
        let (result, forwarded) = {
            tokio::pin!(stream, forward);
            let result = tokio::select! {
                biased;
                result = &mut stream => result,
                _ = &mut forward => return,
            };
            (result, forward.await)
        };
        if forwarded {
            update(match result {
                Ok(_) => BtwUpdate::Done,
                Err(e) => BtwUpdate::Failed {
                    message: e.to_string(),
                },
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use maki_providers::provider::BoxFuture;
    use maki_providers::{
        AgentError, ContentBlock, Effort, ModelInfo, Role, StopReason, StreamResponse,
        ThinkingConfig, TokenUsage,
    };
    use maki_storage::frame::{PromptFacts, StoredFrame};
    use serde_json::json;
    use test_case::test_case;
    use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

    use super::*;

    const Q: &str = "why sqlite?";
    const FRAME_POLICY: &str = "Use the active conversation policy.";
    const ANSWER: &str = "Let me check.";
    const OTHER_MODEL: &str = "anthropic/other-model";
    const THOUGHT: &str = "sqlite needs no server";
    const SIGNATURE: &str = "bound-to-the-old-prefix";
    const CALL_ID: &str = "t1";
    const TOOL: &str = "read";
    const MODEL: &str = "anthropic/claude-opus-4-6";
    const REMINDER_NOT_FIRST: &str = "reminder leads the message";
    const QUESTION_NOT_LAST: &str = "question trails the message";

    struct Recorded {
        messages: Vec<Message>,
        system: String,
        tools: Value,
        opts: RequestOptions,
    }

    struct FakeProvider {
        sent: UnboundedSender<Recorded>,
        script: Vec<ProviderEvent>,
    }

    impl Provider for FakeProvider {
        fn stream_message<'a>(
            &'a self,
            _: &'a Model,
            messages: &'a [Message],
            system: &'a str,
            tools: &'a Value,
            events: &'a UnboundedSender<ProviderEvent>,
            opts: RequestOptions,
            _: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                let _ = self.sent.send(Recorded {
                    messages: messages.to_vec(),
                    system: system.to_owned(),
                    tools: tools.clone(),
                    opts,
                });
                for event in self.script.iter().cloned() {
                    events.send(event).unwrap();
                }
                Ok(StreamResponse {
                    message: Message::default(),
                    usage: TokenUsage::default(),
                    stop_reason: Some(StopReason::EndTurn),
                    input_transformations: Vec::new(),
                })
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn model() -> Model {
        Model::from_spec(MODEL).unwrap()
    }

    fn rendered_frame() -> StoredFrame {
        StoredFrame::new(FRAME_POLICY.into(), String::new(), None, Vec::new())
    }

    fn wire() -> Value {
        json!([{ "name": TOOL }])
    }

    fn thought(signature: Option<&str>) -> ContentBlock {
        ContentBlock::Thinking {
            thinking: THOUGHT.into(),
            signature: signature.map(Into::into),
            reasoning_id: None,
            progress_update: false,
        }
    }

    fn history(frame: Option<StoredFrame>, fitted_for: Option<String>) -> HistorySnapshot {
        let mut snapshot = HistorySnapshot::new(vec![Message {
            role: Role::Assistant,
            content: vec![thought(Some(SIGNATURE))].into(),
            ..Default::default()
        }]);
        snapshot.frame = frame.map(Arc::new);
        snapshot.tools = fitted_for.map(|model| SessionTools {
            model,
            wire: Arc::new(wire()),
        });
        snapshot
    }

    async fn ask(snapshot: Option<&HistorySnapshot>, opts: RequestOptions) -> Recorded {
        let (sent, mut requests) = unbounded_channel();
        let provider = FakeProvider {
            sent,
            script: Vec::new(),
        };
        BtwRequest::new(
            snapshot,
            Q,
            Arc::new(provider),
            model(),
            opts,
            SessionRef::generate(),
        )
        .run(|_| true)
        .await;
        requests.recv().await.unwrap()
    }

    /// An imported session holds a frame with facts and no prompt until its
    /// first run, and an empty system is a 400 on Anthropic.
    #[test_case(None, BTW_FALLBACK_SYSTEM ; "native_fallback")]
    #[test_case(Some(rendered_frame()), FRAME_POLICY ; "stored_frame_precedence")]
    #[test_case(Some(StoredFrame::facts_only(PromptFacts::default())), BTW_FALLBACK_SYSTEM ; "imported_before_first_run")]
    #[tokio::test]
    async fn side_question_uses_the_selected_policy(frame: Option<StoredFrame>, expected: &str) {
        let snapshot = history(frame, None);
        assert_eq!(
            ask(Some(&snapshot), RequestOptions::default()).await.system,
            expected
        );
    }

    /// Some models cannot turn thinking off, so without the session's wire the
    /// old signatures must go or Anthropic rejects the request.
    #[test_case(Some(MODEL.into()), wire(), ThinkingConfig::Effort(Effort::High), Some(SIGNATURE) ; "live_wire_shares_the_cache_prefix")]
    #[test_case(Some(OTHER_MODEL.into()), NO_TOOLS, ThinkingConfig::Off, None ; "switched_model_takes_the_no_tools_path")]
    #[test_case(None, NO_TOOLS, ThinkingConfig::Off, None ; "no_live_wire_unbinds_thinking")]
    #[tokio::test]
    async fn side_question_repeats_the_sessions_tools_and_thinking(
        fitted_for: Option<String>,
        tools: Value,
        thinking: ThinkingConfig,
        signature: Option<&str>,
    ) {
        let snapshot = history(Some(rendered_frame()), fitted_for);
        let opts = RequestOptions {
            thinking: ThinkingConfig::Effort(Effort::High),
            ..Default::default()
        };
        let sent = ask(Some(&snapshot), opts).await;
        assert_eq!(sent.tools, tools);
        assert_eq!(sent.opts.thinking, thinking);
        assert_eq!(*sent.messages[0].content, [thought(signature)]);
    }

    #[tokio::test]
    async fn side_question_closes_a_dangling_tool_call() {
        let calling = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::tool_use(CALL_ID, TOOL, Value::Null)].into(),
            ..Default::default()
        };
        let snapshot = HistorySnapshot::new(vec![calling]);
        let sent = ask(Some(&snapshot), RequestOptions::default()).await;
        let closed = ContentBlock::tool_result(CALL_ID, UNAVAILABLE_RESULT, true);
        assert_eq!(*sent.messages[1].content, [closed]);
        assert_eq!(sent.messages[2], btw_question(Q));
    }

    /// `Done` once never came: the provider's sender outlived the stream, so
    /// the asker spun forever.
    #[test_case(None, BtwUpdate::Done ; "stream_end_is_done")]
    #[test_case(Some(TOOL), BtwUpdate::Failed { message: reached_for_tool(TOOL) } ; "tool_call_is_a_note")]
    #[tokio::test]
    async fn forwards_every_delta_then_ends(tool: Option<&str>, last: BtwUpdate) {
        let mut script = vec![ProviderEvent::TextDelta {
            text: ANSWER.into(),
        }];
        script.extend(tool.map(|name| ProviderEvent::ToolUseStart {
            id: CALL_ID.into(),
            name: name.into(),
        }));
        let provider = FakeProvider {
            sent: unbounded_channel().0,
            script,
        };
        let updates = Mutex::new(Vec::new());
        BtwRequest {
            provider: Arc::new(provider),
            model: model(),
            system: FRAME_POLICY.into(),
            tools: Arc::new(NO_TOOLS),
            messages: vec![btw_question(Q)],
            opts: RequestOptions::default(),
            session_id: SessionRef::generate(),
        }
        .run(|update| {
            updates.lock().unwrap().push(update);
            true
        })
        .await;
        let chunk = BtwUpdate::Chunk {
            kind: ChunkKind::Text,
            delta: ANSWER.into(),
        };
        assert_eq!(updates.into_inner().unwrap(), [chunk, last]);
    }

    fn user_text(msg: &Message) -> String {
        msg.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn injects_reminder_before_question() {
        let text = user_text(&btw_question(Q));
        assert!(text.starts_with(BTW_REMINDER), "{REMINDER_NOT_FIRST}");
        assert!(text.ends_with(Q), "{QUESTION_NOT_LAST}");
    }
}
