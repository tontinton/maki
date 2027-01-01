use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::Duration;

use futures::TryStreamExt;
use reqwest::Client;
use reqwest::header::HeaderMap;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};

use crate::model::Model;
use crate::providers::copilot::copilot_usd;
use crate::providers::openai_compat::{StreamedText, assistant_response, tool_parameters};
use crate::providers::{ResolvedAuth, SseBody, ok_sse, parse_tool_input, sse_error_status};
use crate::types::EffortDialect;
use crate::{
    AgentError, ContentBlock, Message, ProviderEvent, Role, StopReason, StreamResponse,
    ThinkingConfig, TokenUsage, dialect,
};

const RESPONSES_PATH: &str = "/responses";
const FAILED_RESPONSE_STATUS: u16 = 500;
const CONTENT_FILTER_REASON: &str = "content_filter";

pub(crate) enum SystemChannel {
    Instructions,
    DeveloperMessage,
}

/// GPT-6.2 and later append top-level `instructions` after `input` and bill
/// them at the uncached rate on every request, so a stable system prompt
/// belongs in a leading `developer` message instead, where the prefix cache
/// picks it up from the second step on (see the "Using GPT-6.2" guide and
/// opencode PR anomalyco/opencode#64542 for the measurements).
pub(crate) fn build_body(
    model: &Model,
    messages: &[Message],
    system: &str,
    tools: &Value,
    replay_reasoning: bool,
    system_channel: SystemChannel,
) -> Value {
    let mut input = convert_input(messages, replay_reasoning, &model.spec());
    if matches!(system_channel, SystemChannel::DeveloperMessage)
        && !system.is_empty()
        && let Value::Array(items) = &mut input
    {
        items.insert(
            0,
            json!({
                "type": "message",
                "role": "developer",
                "content": [{"type": "input_text", "text": system}]
            }),
        );
    }
    let wire_tools = convert_tools(tools);

    // agent-client-protocol-schema turns on serde_json's preserve_order in the
    // maki binary, so the instructions arm repeats the fields to serialize
    // exactly like the pre-channel wire: xAI, compat and local backends keep
    // receiving byte-identical bodies.
    let mut body = match system_channel {
        SystemChannel::Instructions => json!({
            "model": model.id,
            "instructions": system,
            "input": input,
            "stream": true,
            "store": false,
        }),
        SystemChannel::DeveloperMessage => json!({
            "model": model.id,
            "input": input,
            "stream": true,
            "store": false,
        }),
    };
    if wire_tools.as_array().is_some_and(|a| !a.is_empty()) {
        body["tools"] = wire_tools;
    }
    body
}

pub(crate) fn apply_responses_reasoning(
    body: &mut Value,
    thinking: ThinkingConfig,
    model: &Model,
    dialect: &EffortDialect,
) {
    if let Some(effort) = thinking.effort_str(dialect, model) {
        let mut reasoning = json!({ "effort": effort });
        if effort != dialect::OFF {
            reasoning["summary"] = json!("auto");
        }
        body["reasoning"] = reasoning;
    }
}

pub(crate) fn convert_input(
    messages: &[Message],
    replay_reasoning: bool,
    model_spec: &str,
) -> Value {
    let mut input = Vec::new();

    for msg in messages {
        match msg.role {
            Role::User => {
                for block in msg.content.iter() {
                    match block {
                        ContentBlock::Text { text } => {
                            input.push(json!({
                                "type": "message",
                                "role": "user",
                                "content": [{"type": "input_text", "text": text}]
                            }));
                        }
                        ContentBlock::Image { source, .. } => {
                            input.push(json!({
                                "type": "message",
                                "role": "user",
                                "content": [{"type": "input_image", "image_url": source.to_data_url()}]
                            }));
                        }
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } => {
                            input.push(json!({
                                "type": "function_call_output",
                                "call_id": tool_use_id,
                                "output": crate::types::non_empty_tool_result(content),
                            }));
                        }
                        ContentBlock::ToolUse { .. }
                        | ContentBlock::Thinking { .. }
                        | ContentBlock::RedactedThinking { .. }
                        | ContentBlock::EncryptedReasoning { .. }
                        | ContentBlock::Unknown(_) => {}
                    }
                }
            }
            Role::Assistant => {
                let mut reasoning = String::new();
                let mut reasoning_id = None;
                let mut encrypted_reasoning = Vec::new();
                let mut text_parts = Vec::new();
                let mut tool_calls = Vec::new();

                for block in msg.content.iter() {
                    match block {
                        ContentBlock::Thinking {
                            thinking,
                            reasoning_id: id,
                            ..
                        } => {
                            reasoning.push_str(thinking);
                            reasoning_id = reasoning_id.or_else(|| id.clone());
                        }
                        ContentBlock::EncryptedReasoning {
                            data,
                            reasoning_id: id,
                            model: writer,
                        } => {
                            // Only the model that wrote the blob can read it
                            // back, so anything else is dropped, id included.
                            if replay_reasoning && writer.as_deref() == Some(model_spec) {
                                let mut item = json!({
                                    "type": "reasoning",
                                    "summary": [],
                                    "encrypted_content": data,
                                });
                                if let Some(id) = id {
                                    item["id"] = json!(id);
                                }
                                encrypted_reasoning.push(item);
                            }
                        }
                        ContentBlock::Text { text } => text_parts.push(text.as_str()),
                        ContentBlock::ToolUse {
                            id, name, input, ..
                        } => {
                            tool_calls.push((id, name, input));
                        }
                        ContentBlock::ToolResult { .. }
                        | ContentBlock::Image { .. }
                        | ContentBlock::RedactedThinking { .. }
                        | ContentBlock::Unknown(_) => {}
                    }
                }

                // A provider that returns its reasoning encrypted only takes
                // those items back, never the plaintext next to them.
                if !encrypted_reasoning.is_empty() {
                    input.extend(encrypted_reasoning);
                } else if replay_reasoning && !reasoning.is_empty() {
                    let mut item = json!({
                        "type": "reasoning",
                        "summary": [],
                        "content": [{"type": "reasoning_text", "text": reasoning}]
                    });
                    if let Some(id) = reasoning_id {
                        item["id"] = json!(id);
                    }
                    input.push(item);
                }

                if !text_parts.is_empty() {
                    let joined = text_parts.join("");
                    input.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": joined}]
                    }));
                }

                for (id, name, args) in tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": id,
                        "name": name,
                        "arguments": args.to_string(),
                    }));
                }
            }
        }
    }

    Value::Array(input)
}

pub(crate) fn convert_tools(anthropic_tools: &Value) -> Value {
    let Some(tools) = anthropic_tools.as_array() else {
        return json!([]);
    };

    Value::Array(
        tools
            .iter()
            .filter_map(|t| {
                Some(json!({
                    "type": "function",
                    "name": t.get("name")?,
                    "description": t.get("description")?,
                    "parameters": tool_parameters(t),
                    "strict": false,
                }))
            })
            .collect(),
    )
}

static SUMMARY_REJECTED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn summary_rejected(base: &str) -> bool {
    SUMMARY_REJECTED.lock().unwrap().contains(base)
}

fn reject_summary(base: &str) {
    SUMMARY_REJECTED.lock().unwrap().insert(base.to_owned());
}

fn has_summary(body: &Value) -> bool {
    body.get("reasoning")
        .and_then(|reasoning| reasoning.get("summary"))
        .is_some()
}

fn strip_summary(body: &mut Value) {
    if let Some(reasoning) = body.get_mut("reasoning").and_then(Value::as_object_mut) {
        reasoning.remove("summary");
    }
}

/// `headers` are the provider's own for this request: over maki's, under
/// the credentials. Without `replay_reasoning` encrypted reasoning is dropped,
/// as nothing would ever read it.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn do_stream(
    client: &Client,
    model: &crate::model::Model,
    headers: &HeaderMap,
    body: &Value,
    event_tx: &UnboundedSender<ProviderEvent>,
    auth: &ResolvedAuth,
    stream_timeout: Duration,
    replay_reasoning: bool,
) -> Result<StreamResponse, AgentError> {
    let base = auth.base_url.as_deref().ok_or_else(|| AgentError::Config {
        message: "Responses API requires a base_url in auth".into(),
    })?;
    let mut body = Cow::Borrowed(body);
    if summary_rejected(base) && has_summary(&body) {
        strip_summary(body.to_mut());
    }
    let result = post_responses(
        client,
        model,
        headers,
        &body,
        event_tx,
        auth,
        base,
        stream_timeout,
        replay_reasoning,
    )
    .await;
    match result {
        Err(err) if has_summary(&body) && err.is_unsupported_reasoning_summary() => {
            reject_summary(base);
            strip_summary(body.to_mut());
            post_responses(
                client,
                model,
                headers,
                &body,
                event_tx,
                auth,
                base,
                stream_timeout,
                replay_reasoning,
            )
            .await
        }
        result => result,
    }
}

#[allow(clippy::too_many_arguments)]
async fn post_responses(
    client: &Client,
    model: &crate::model::Model,
    headers: &HeaderMap,
    body: &Value,
    event_tx: &UnboundedSender<ProviderEvent>,
    auth: &ResolvedAuth,
    base: &str,
    stream_timeout: Duration,
    replay_reasoning: bool,
) -> Result<StreamResponse, AgentError> {
    let json_body = serde_json::to_vec(body)?;

    let request = auth.finish(
        client
            .post(format!("{base}{RESPONSES_PATH}"))
            .header("content-type", "application/json")
            .headers(headers.clone())
            .body(json_body),
    )?;

    debug!(
        model = %model.id,
        provider = "OpenAI Coding Plan",
        "sending Responses API request"
    );

    let writer = replay_reasoning.then(|| model.spec());
    ok_sse(client, request, stream_timeout, |body| {
        parse_sse(body, event_tx, writer.as_deref())
    })
    .await
    .map_err(AgentError::without_output_cap)
}

struct ToolAccumulator {
    output_index: u64,
    call_id: String,
    name: String,
    arguments: String,
}

fn accumulator<'a>(
    accumulators: &'a mut [ToolAccumulator],
    event: &Value,
) -> Option<&'a mut ToolAccumulator> {
    match event["output_index"].as_u64() {
        Some(index) => accumulators
            .iter_mut()
            .find(|acc| acc.output_index == index),
        None => accumulators.last_mut(),
    }
}

fn text_or_json(value: &Value) -> Cow<'_, str> {
    match value {
        Value::String(text) => Cow::Borrowed(text.as_str()),
        Value::Object(object) => Cow::Owned(serde_json::to_string(object).unwrap_or_default()),
        _ => Cow::Borrowed(""),
    }
}

/// `writer` is the spec stamped on encrypted reasoning, `None` to drop it.
pub(crate) async fn parse_sse(
    mut events: SseBody,
    event_tx: &UnboundedSender<ProviderEvent>,
    writer: Option<&str>,
) -> Result<StreamResponse, AgentError> {
    let mut streamed = StreamedText::default();
    let mut tool_accumulators: Vec<ToolAccumulator> = Vec::new();
    let mut usage = TokenUsage::default();
    let mut stop_reason: Option<StopReason> = None;
    let mut content_blocks: Vec<ContentBlock> = Vec::new();

    while let Some(event) = events.try_next().await? {
        let Some(data) = event.data.as_deref().map(str::trim) else {
            continue;
        };
        let current_event = event.event.as_deref().map_or("", str::trim);

        if current_event == "error" {
            if let Ok(ev) = serde_json::from_str::<crate::providers::SseErrorPayload>(data) {
                warn!(error_type = %ev.error.r#type, message = %ev.error.message, "SSE error in stream");
                return Err(ev.into_agent_error());
            }
            let parsed: Value = serde_json::from_str(data).unwrap_or_default();
            let message = parsed["message"]
                .as_str()
                .unwrap_or("unknown error")
                .to_string();
            return Err(AgentError::api(FAILED_RESPONSE_STATUS, message));
        }

        let Ok(parsed) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        let event = if current_event.is_empty() {
            parsed["type"].as_str().unwrap_or_default()
        } else {
            current_event
        };

        match event {
            "response.output_text.delta" => {
                if let Some(delta) = parsed["delta"].as_str() {
                    streamed.push_text(delta.to_owned(), event_tx)?;
                }
            }

            "response.output_item.added" => {
                let item = &parsed["item"];
                let output_index = parsed["output_index"]
                    .as_u64()
                    .unwrap_or(tool_accumulators.len() as u64);
                match item["type"].as_str() {
                    Some("function_call") => {
                        let call_id = item["call_id"].as_str().unwrap_or_default().to_string();
                        let name = item["name"].as_str().unwrap_or_default().to_string();
                        if !name.is_empty() {
                            event_tx.send(ProviderEvent::ToolUseStart {
                                id: call_id.clone(),
                                name: name.clone(),
                            })?;
                        }
                        tool_accumulators.push(ToolAccumulator {
                            output_index,
                            call_id,
                            name,
                            arguments: String::new(),
                        });
                    }
                    Some("reasoning") => {
                        streamed.reasoning_id = item["id"].as_str().map(str::to_owned);
                    }
                    _ => {}
                }
            }

            "response.function_call_arguments.delta" => {
                let delta = text_or_json(&parsed["delta"]);
                if !delta.is_empty()
                    && let Some(acc) = accumulator(&mut tool_accumulators, &parsed)
                {
                    acc.arguments.push_str(&delta);
                }
            }

            "response.in_progress" => {
                if let Some(pp) = parsed.get("prompt_progress") {
                    let processed = pp["processed"].as_u64().unwrap_or(0) as u32;
                    let total = pp["total"].as_u64().unwrap_or(0) as u32;
                    let cache = pp["cache"].as_u64().unwrap_or(0) as u32;
                    event_tx.send(ProviderEvent::PromptProgress {
                        processed,
                        total,
                        cache,
                    })?;
                }
            }

            "response.output_item.done" => {
                let item = &parsed["item"];
                if item["type"].as_str() == Some("reasoning")
                    && let Some(writer) = writer
                    && let Some(encrypted) = item["encrypted_content"].as_str()
                    && !encrypted.is_empty()
                {
                    content_blocks.push(ContentBlock::EncryptedReasoning {
                        reasoning_id: item["id"]
                            .as_str()
                            .filter(|id| !id.is_empty())
                            .map(str::to_owned),
                        model: Some(writer.to_owned()),
                        data: encrypted.to_owned(),
                    });
                }
                if item["type"].as_str() == Some("function_call") {
                    let call_id = item["call_id"].as_str().unwrap_or_default().to_string();
                    let name = item["name"].as_str().unwrap_or_default().to_string();
                    let arguments = text_or_json(&item["arguments"]).into_owned();
                    if let Some(acc) = accumulator(&mut tool_accumulators, &parsed) {
                        let should_emit_start = acc.name.is_empty() && !name.is_empty();
                        if acc.call_id.is_empty() {
                            acc.call_id = call_id.clone();
                        }
                        if acc.name.is_empty() {
                            acc.name = name.clone();
                        }
                        if !arguments.is_empty() {
                            acc.arguments = arguments;
                        }
                        if should_emit_start {
                            event_tx.send(ProviderEvent::ToolUseStart {
                                id: acc.call_id.clone(),
                                name: acc.name.clone(),
                            })?;
                        }
                    } else {
                        if !name.is_empty() {
                            event_tx.send(ProviderEvent::ToolUseStart {
                                id: call_id.clone(),
                                name: name.clone(),
                            })?;
                        }
                        tool_accumulators.push(ToolAccumulator {
                            output_index: tool_accumulators.len() as u64,
                            call_id,
                            name,
                            arguments,
                        });
                    }
                }
            }

            "response.reasoning_text.delta" | "response.reasoning_summary_text.delta" => {
                if let Some(delta) = parsed["delta"].as_str() {
                    streamed.push_reasoning(delta.to_owned(), event_tx)?;
                }
            }

            "response.reasoning_summary_part.added" if !streamed.reasoning.is_empty() => {
                streamed.push_reasoning("\n\n".to_owned(), event_tx)?;
            }

            "response.completed" => {
                if let Some(parsed_usage) = parse_usage(&parsed) {
                    usage = parsed_usage;
                }
                let status = parsed["response"]["status"].as_str().unwrap_or("completed");
                stop_reason = Some(match status {
                    "completed" => {
                        if tool_accumulators.is_empty() {
                            StopReason::EndTurn
                        } else {
                            StopReason::ToolUse
                        }
                    }
                    "incomplete" => incomplete_reason(&parsed),
                    _ => StopReason::EndTurn,
                });
            }

            "response.incomplete" => {
                if let Some(parsed_usage) = parse_usage(&parsed) {
                    usage = parsed_usage;
                }
                stop_reason = Some(incomplete_reason(&parsed));
            }

            "response.failed" => {
                let error = &parsed["response"]["error"];
                let message = error["message"]
                    .as_str()
                    .unwrap_or("response generation failed")
                    .to_string();
                let status = error["code"]
                    .as_str()
                    .and_then(sse_error_status)
                    .unwrap_or(FAILED_RESPONSE_STATUS);
                return Err(AgentError::api(status, message));
            }

            _ => {}
        }
    }

    content_blocks.extend(streamed.into_blocks());

    for acc in tool_accumulators {
        let block = match parse_tool_input(&acc.name, &acc.arguments) {
            Ok(input) => ContentBlock::tool_use(acc.call_id, acc.name, input),
            Err(error) => ContentBlock::invalid_tool_use(acc.call_id, acc.name, error),
        };
        content_blocks.push(block);
    }

    Ok(assistant_response(content_blocks, usage, stop_reason))
}

fn incomplete_reason(event: &Value) -> StopReason {
    match event["response"]["incomplete_details"]["reason"].as_str() {
        Some(CONTENT_FILTER_REASON) => StopReason::Refusal,
        _ => StopReason::MaxTokens,
    }
}

/// The usage a `response.completed` or `response.incomplete` event carries.
fn parse_usage(event: &Value) -> Option<TokenUsage> {
    let u = event["response"].get("usage")?;
    let input_tokens = u["input_tokens"].as_u64().unwrap_or(0);
    let output_tokens = u["output_tokens"].as_u64().unwrap_or(0);

    let cached = u["input_tokens_details"]["cached_tokens"]
        .as_u64()
        .unwrap_or(0);

    Some(TokenUsage {
        input: input_tokens.saturating_sub(cached),
        output: output_tokens,
        cache_read: cached,
        cache_creation: 0,
        cost: copilot_usd(&event["copilot_usage"]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::iter;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    use crate::Overflow;
    use crate::providers::wire_fixture::{
        LINK_ON_THE_WIRE, SYSTEM, TOOL_USE_ID, image_result, tool_load_turn, tools,
    };
    use crate::test_support::{Canned, serve, sse_body, sse_event};

    const OVERLOAD_MESSAGE: &str = "Our servers are currently overloaded. Please try again later.";
    const BAD_REQUEST_MESSAGE: &str = "Invalid value for 'model'";
    const RATE_LIMIT_MESSAGE: &str = "Rate limit hit";
    const TOOL_NAME: &str = "word_count";
    const TOOL_DESCRIPTION: &str = "Count words.";
    const TOOL_MUST_SURVIVE: &str = "a tool without a schema still belongs in the request";
    const REFUSED_FOR_SIZE: &[Canned] = &[Canned::json(
        400,
        r#"{"error":{"message":"the request is too long for this model's context"}}"#,
    )];

    #[test]
    fn strip_summary_keeps_effort() {
        let mut body = json!({"reasoning": {"effort": "high", "summary": "auto"}});
        assert!(has_summary(&body));
        strip_summary(&mut body);
        assert!(!has_summary(&body));
        assert_eq!(body, json!({"reasoning": {"effort": "high"}}));
    }

    #[test]
    fn summary_memo_records_rejection_once() {
        let base = "https://summary-memo.test/v1";
        assert!(!summary_rejected(base));
        reject_summary(base);
        assert!(summary_rejected(base));
    }

    #[test]
    fn convert_tools_defaults_missing_parameters() {
        let tools = json!([{ "name": TOOL_NAME, "description": TOOL_DESCRIPTION }]);
        let converted = convert_tools(&tools);
        assert_eq!(
            converted[0]["name"],
            json!(TOOL_NAME),
            "{TOOL_MUST_SURVIVE}"
        );
        assert_eq!(
            converted[0]["parameters"],
            json!({"type": "object", "properties": {}, "additionalProperties": true})
        );
    }

    #[test_case(SystemChannel::DeveloperMessage, SYSTEM_PROMPT, None, "developer", SYSTEM_PROMPT, 2 ; "developer_message_leads_the_input")]
    #[test_case(SystemChannel::Instructions, SYSTEM_PROMPT, Some(SYSTEM_PROMPT), "user", USER_PROMPT, 1 ; "instructions_wire_keeps_system_out_of_input")]
    #[test_case(SystemChannel::DeveloperMessage, "", None, "user", USER_PROMPT, 1 ; "empty_system_skips_the_developer_message")]
    fn build_body_routes_the_system_prompt_by_channel(
        channel: SystemChannel,
        system: &str,
        expected_instructions: Option<&str>,
        expected_first_role: &str,
        expected_first_text: &str,
        expected_input_len: usize,
    ) {
        let model = Model::from_spec(GPT_SPEC).unwrap();
        let messages = vec![Message::user(USER_PROMPT.to_string())];
        let body = build_body(&model, &messages, system, &json!([]), false, channel);

        assert_eq!(
            body["input"][0],
            json!({
                "type": "message",
                "role": expected_first_role,
                "content": [{"type": "input_text", "text": expected_first_text}]
            })
        );
        assert_eq!(
            body.get("instructions").and_then(Value::as_str),
            expected_instructions
        );
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), expected_input_len);
        assert_eq!(
            input.last().unwrap()["content"][0]["text"],
            json!(USER_PROMPT)
        );
    }

    /// Keys are sorted, see `request_body_wire_format` in `anthropic/shared.rs`.
    #[test_case(SystemChannel::DeveloperMessage, "responses_body_developer_message" ; "developer_message")]
    #[test_case(SystemChannel::Instructions, "responses_body_instructions" ; "instructions")]
    fn request_body_wire_format(channel: SystemChannel, snapshot: &str) {
        let body = build_body(
            &Model::from_spec(GPT_SPEC).unwrap(),
            &tool_load_turn(),
            SYSTEM,
            &tools(),
            true,
            channel,
        );
        insta::with_settings!({sort_maps => true}, {
            insta::assert_json_snapshot!(snapshot, body);
        });
    }

    /// `build_body` sends no output cap, so a refusal that blames neither half
    /// must not send the agent off to ask for less.
    #[tokio::test]
    async fn a_refusal_for_size_blames_the_prompt() {
        let (base_url, _requests) = serve(REFUSED_FOR_SIZE);
        let (tx, _rx) = unbounded_channel();

        let error = do_stream(
            &Client::new(),
            &Model::from_spec(GPT_SPEC).unwrap(),
            &HeaderMap::new(),
            &json!({}),
            &tx,
            &ResolvedAuth::for_test(Some(base_url), Vec::new()),
            Duration::from_secs(1),
            false,
        )
        .await
        .unwrap_err();

        assert_eq!(error.overflow(), Some(Overflow::Prompt));
    }

    async fn run_sse(sse: &str) -> (Result<StreamResponse, AgentError>, Vec<ProviderEvent>) {
        let (tx, mut rx) = unbounded_channel();
        let result = parse_sse(sse_body(sse.as_bytes()), &tx, Some(MODEL)).await;
        (result, iter::from_fn(|| rx.try_recv().ok()).collect())
    }

    const COPILOT_NANO_AIU: u64 = 375_000;
    const COPILOT_USD: f64 = 0.00000375;

    const GPT_SPEC: &str = "openai/gpt-5.5";
    const SYSTEM_PROMPT: &str = "You are maki, an interactive CLI coding agent.";
    const USER_PROMPT: &str = "hello";

    #[test_case("response.completed", "completed", StopReason::EndTurn, json!({"total_nano_aiu": COPILOT_NANO_AIU}), Some(COPILOT_USD) ; "completed")]
    #[test_case("response.incomplete", "incomplete", StopReason::MaxTokens, json!({"total_nano_aiu": COPILOT_NANO_AIU}), Some(COPILOT_USD) ; "incomplete")]
    #[test_case("response.completed", "completed", StopReason::EndTurn, json!({"token_details": []}), None ; "no_total")]
    #[test_case("response.completed", "completed", StopReason::EndTurn, json!({"total_nano_aiu": COPILOT_NANO_AIU as f64}), Some(COPILOT_USD) ; "float_total")]
    #[test_case("response.completed", "completed", StopReason::EndTurn, json!({"total_nano_aiu": "375000"}), None ; "string_total")]
    #[test_case("response.completed", "completed", StopReason::EndTurn, json!("billed"), None ; "not_an_object")]
    #[tokio::test]
    async fn parse_sse_copilot_usage_prices_the_turn(
        event: &str,
        status: &str,
        stop: StopReason,
        copilot_usage: Value,
        cost: Option<f64>,
    ) {
        let sse = sse_event(
            event,
            &json!({
                "copilot_usage": copilot_usage,
                "response": {"status": status, "usage": {"input_tokens": 100, "output_tokens": 10}},
            }),
        );

        let (resp, _events) = run_sse(&sse).await;
        let resp = resp.unwrap();

        assert_eq!(
            resp.usage,
            TokenUsage {
                input: 100,
                output: 10,
                cache_creation: 0,
                cache_read: 0,
                cost,
            }
        );
        assert_eq!(resp.stop_reason, Some(stop));
    }

    #[tokio::test]
    async fn parse_sse_text_and_usage() {
        let sse = "\
event: response.output_text.delta\n\
data: {\"delta\":\"Hello\"}\n\
\n\
event: response.output_text.delta\n\
data: {\"delta\":\" world\"}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":100,\"output_tokens\":10,\"input_tokens_details\":{\"cached_tokens\":40}}}}\n\
\n";

        let (resp, events) = run_sse(sse).await;
        let resp = resp.unwrap();

        assert_eq!(resp.usage.input, 60);
        assert_eq!(resp.usage.output, 10);
        assert_eq!(resp.usage.cache_read, 40);
        assert_eq!(resp.stop_reason, Some(StopReason::EndTurn));
        assert!(
            matches!(&resp.message.content[0], ContentBlock::Text { text } if text == "Hello world")
        );

        let deltas: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, vec!["Hello", " world"]);
    }

    #[tokio::test]
    async fn parse_sse_tool_calls() {
        let sse = "\
event: response.output_item.added\n\
data: {\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"bash\"}}\n\
\n\
event: response.output_item.added\n\
data: {\"output_index\":1,\"item\":{\"type\":\"function_call\",\"call_id\":\"c2\",\"name\":\"read\"}}\n\
\n\
event: response.function_call_arguments.delta\n\
data: {\"output_index\":0,\"delta\":\"{\\\"command\\\": \\\"ls\\\"}\"}\n\
\n\
event: response.function_call_arguments.delta\n\
data: {\"output_index\":1,\"delta\":\"{\\\"path\\\": \\\"/tmp\\\"}\"}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":3}}}\n\
\n";

        let (resp, events) = run_sse(sse).await;
        let resp = resp.unwrap();

        let tools: Vec<_> = resp.message.tool_uses().collect();
        assert_eq!(tools.len(), 2);
        assert_eq!((tools[0].0, tools[0].1), ("c1", "bash"));
        assert_eq!(tools[0].2["command"], "ls");
        assert_eq!((tools[1].0, tools[1].1), ("c2", "read"));
        assert_eq!(tools[1].2["path"], "/tmp");
        assert_eq!(resp.stop_reason, Some(StopReason::ToolUse));

        let starts: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::ToolUseStart { id, name } => Some((id.as_str(), name.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(starts, vec![("c1", "bash"), ("c2", "read")]);
    }

    // Codex hides an overload in `code` on an otherwise healthy 200 stream, so these tags are what
    // decide between backing off and giving up: https://github.com/tontinton/maki/issues/777
    #[test_case("service_unavailable_error", "server_is_overloaded", OVERLOAD_MESSAGE, 529, true ; "codex_overload")]
    #[test_case("overloaded_error", "", OVERLOAD_MESSAGE, 529, true                              ; "overload_without_code")]
    #[test_case("invalid_request_error", "invalid_value", BAD_REQUEST_MESSAGE, 400, false        ; "bad_request")]
    #[tokio::test]
    async fn parse_sse_error_event(
        error_type: &str,
        code: &str,
        message: &str,
        status: u16,
        retryable: bool,
    ) {
        let data = json!({
            "type": "error",
            "error": { "type": error_type, "code": code, "message": message },
        });

        let (result, _) = run_sse(&format!("event: error\ndata: {data}\n\n")).await;
        let err = result.unwrap_err();
        assert_eq!(err.to_string(), format!("API error ({status}): {message}"));
        assert_eq!(err.is_retryable(), retryable);
    }

    #[test_case("rate_limit_exceeded", RATE_LIMIT_MESSAGE, 429 ; "rate_limit")]
    #[test_case("server_is_overloaded", OVERLOAD_MESSAGE, 529  ; "overload")]
    #[tokio::test]
    async fn parse_sse_response_failed(code: &str, message: &str, status: u16) {
        let data = json!({
            "response": { "error": { "code": code, "message": message } },
        });

        let (result, _) = run_sse(&format!("event: response.failed\ndata: {data}\n\n")).await;
        let err = result.unwrap_err();
        assert_eq!(err.to_string(), format!("API error ({status}): {message}"));
        assert!(err.is_retryable());
    }

    #[tokio::test]
    async fn parse_sse_incomplete_response() {
        let sse = "\
event: response.output_text.delta\n\
data: {\"delta\":\"partial\"}\n\
\n\
event: response.incomplete\n\
data: {\"response\":{\"status\":\"incomplete\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\
\n";

        let (resp, _) = run_sse(sse).await;
        let resp = resp.unwrap();
        assert_eq!(resp.stop_reason, Some(StopReason::MaxTokens));
        assert!(
            matches!(&resp.message.content[0], ContentBlock::Text { text } if text == "partial")
        );
    }

    #[tokio::test]
    async fn parse_sse_content_filter_is_a_refusal() {
        let sse = sse_event(
            "response.incomplete",
            &json!({"response": {
                "status": "incomplete",
                "incomplete_details": {"reason": CONTENT_FILTER_REASON},
            }}),
        );

        let (resp, _) = run_sse(&sse).await;
        assert_eq!(resp.unwrap().stop_reason, Some(StopReason::Refusal));
    }

    #[test]
    fn convert_input_structure() {
        let messages = vec![
            Message::user("hello".to_string()),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Text {
                        text: "thinking...".to_string(),
                    },
                    ContentBlock::tool_use("tc_1", "bash", json!({"command": "ls"})),
                ]
                .into(),
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result("tc_1", "file.txt", false)].into(),
                ..Default::default()
            },
        ];

        let input = convert_input(&messages, false, MODEL);
        let items = input.as_array().unwrap();

        assert_eq!(items[0]["type"], "message");
        assert_eq!(items[0]["role"], "user");
        assert_eq!(items[0]["content"][0]["type"], "input_text");
        assert_eq!(items[0]["content"][0]["text"], "hello");

        assert_eq!(items[1]["type"], "message");
        assert_eq!(items[1]["role"], "assistant");
        assert_eq!(items[1]["content"][0]["type"], "output_text");
        assert_eq!(items[1]["content"][0]["text"], "thinking...");

        assert_eq!(items[2]["type"], "function_call");
        assert_eq!(items[2]["call_id"], "tc_1");
        assert_eq!(items[2]["name"], "bash");

        assert_eq!(items[3]["type"], "function_call_output");
        assert_eq!(items[3]["call_id"], "tc_1");
        assert_eq!(items[3]["output"], "file.txt");
    }

    const ENCRYPTED: &str = "rt1.0.opaque";
    const LATER_ENCRYPTED: &str = "rt1.1.opaque";
    const MODEL: &str = "subq/mistral-large-4";

    fn encrypted_reasoning(writer: Option<&str>) -> ContentBlock {
        ContentBlock::EncryptedReasoning {
            data: ENCRYPTED.to_string(),
            reasoning_id: Some("rs_1".to_string()),
            model: writer.map(str::to_owned),
        }
    }

    #[test]
    fn convert_input_replays_encrypted_reasoning_verbatim() {
        let assistant = Message {
            role: Role::Assistant,
            content: vec![
                encrypted_reasoning(Some(MODEL)),
                ContentBlock::EncryptedReasoning {
                    data: LATER_ENCRYPTED.to_string(),
                    reasoning_id: Some("rs_2".to_string()),
                    model: Some(MODEL.to_string()),
                },
                ContentBlock::ToolUse {
                    id: "call_1".to_string(),
                    name: "word_count".to_string(),
                    input: json!({"text": "a b c"}),
                    thought_signature: None,
                    input_error: None,
                },
            ]
            .into(),
            ..Default::default()
        };
        let messages = [Message::user("count".to_string()), assistant];

        let input = convert_input(&messages, true, MODEL);
        let items = input.as_array().unwrap();

        assert_eq!(items[1]["type"], "reasoning");
        assert_eq!(items[1]["summary"], json!([]));
        assert_eq!(items[1]["encrypted_content"], ENCRYPTED);
        assert_eq!(items[1]["id"], "rs_1");
        assert!(items[1].get("content").is_none());
        assert_eq!(items[2]["encrypted_content"], LATER_ENCRYPTED);
        assert_eq!(items[2]["id"], "rs_2");
        assert_eq!(items[3]["type"], "function_call");

        let dropped = convert_input(&messages, false, MODEL);
        assert_eq!(dropped[1]["type"], "function_call");
    }

    /// The blob only decrypts for the model that wrote it, so a session that
    /// switched models or providers must not send it back, id included.
    #[test_case(Some("xai/grok-4") ; "another provider")]
    #[test_case(Some("subq/mistral-small-latest") ; "another model of the same provider")]
    #[test_case(None ; "written before the writer was kept")]
    fn convert_input_skips_foreign_encrypted_reasoning(writer: Option<&str>) {
        let assistant = Message {
            role: Role::Assistant,
            content: vec![
                encrypted_reasoning(writer),
                ContentBlock::Text {
                    text: "answer".to_string(),
                },
            ]
            .into(),
            ..Default::default()
        };
        let messages = [Message::user("count".to_string()), assistant];

        let input = convert_input(&messages, true, MODEL);

        assert_eq!(input[1]["type"], "message");
        assert_eq!(input[1]["content"][0]["text"], "answer");
    }

    #[test_case(Some(MODEL), &[(ENCRYPTED, "rs_1"), (LATER_ENCRYPTED, "rs_2")] ; "every item, stamped with its writer")]
    #[test_case(None, &[] ; "none when nothing would replay them")]
    #[tokio::test]
    async fn parse_sse_keeps_encrypted_reasoning(writer: Option<&str>, expected: &[(&str, &str)]) {
        let sse = "\
event: response.output_item.added\n\
data: {\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[],\"status\":\"in_progress\"}}\n\
\n\
event: response.output_item.done\n\
data: {\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[],\"encrypted_content\":\"rt1.0.opaque\",\"status\":\"completed\"}}\n\
\n\
event: response.output_item.done\n\
data: {\"output_index\":1,\"item\":{\"id\":\"rs_2\",\"type\":\"reasoning\",\"summary\":[],\"encrypted_content\":\"rt1.1.opaque\",\"status\":\"completed\"}}\n\
\n\
event: response.output_text.delta\n\
data: {\"delta\":\"pong\"}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\
\n";

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, writer)
            .await
            .unwrap();

        let mut blocks: Vec<ContentBlock> = expected
            .iter()
            .map(|(data, id)| ContentBlock::EncryptedReasoning {
                data: data.to_string(),
                reasoning_id: Some(id.to_string()),
                model: writer.map(str::to_owned),
            })
            .collect();
        blocks.push(ContentBlock::Text {
            text: "pong".to_string(),
        });
        assert_eq!(resp.message.content, blocks.into());
    }

    #[tokio::test]
    async fn parse_sse_ignores_empty_encrypted_reasoning() {
        let sse = "\
event: response.output_item.added\n\
data: {\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[],\"status\":\"in_progress\"}}\n\
\n\
event: response.reasoning_text.delta\n\
data: {\"delta\":\"plain\"}\n\
\n\
event: response.output_item.done\n\
data: {\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[],\"encrypted_content\":\"\",\"status\":\"completed\"}}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\
\n";

        let (resp, _) = run_sse(sse).await;
        let resp = resp.unwrap();

        assert!(
            matches!(&resp.message.content[0], ContentBlock::Thinking { thinking, reasoning_id, .. } if thinking == "plain" && reasoning_id.as_deref() == Some("rs_1")),
            "{:?}",
            resp.message.content
        );
        assert!(
            !resp
                .message
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::EncryptedReasoning { .. })),
            "an empty encrypted_content is a placeholder, not encrypted reasoning: {:?}",
            resp.message.content
        );
    }

    #[test]
    fn convert_input_replays_past_reasoning() {
        let assistant = |reasoning_id: Option<String>| Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "weighing it".to_string(),
                    signature: None,
                    reasoning_id,
                    progress_update: false,
                },
                ContentBlock::Text {
                    text: "answer".to_string(),
                },
            ]
            .into(),
            ..Default::default()
        };
        let messages = [Message::user("hello".to_string()), assistant(None)];

        let input = convert_input(&messages, true, MODEL);
        let items = input.as_array().unwrap();

        assert_eq!(items[1]["type"], "reasoning");
        assert_eq!(items[1]["summary"], json!([]));
        assert_eq!(items[1]["content"][0]["type"], "reasoning_text");
        assert_eq!(items[1]["content"][0]["text"], "weighing it");
        assert!(items[1].get("id").is_none());
        assert_eq!(items[2]["type"], "message");
        assert_eq!(items[2]["role"], "assistant");
        assert_eq!(items[2]["content"][0]["text"], "answer");

        let dropped = convert_input(&messages, false, MODEL);
        assert_eq!(dropped[1]["type"], "message");
        assert_eq!(dropped[1]["role"], "assistant");

        let with_id = [
            Message::user("hello".to_string()),
            assistant(Some("rs_1".to_string())),
        ];
        let input = convert_input(&with_id, true, MODEL);
        assert_eq!(input[1]["id"], "rs_1");
    }

    #[test]
    fn the_call_of_an_image_never_reaches_the_wire() {
        assert_eq!(
            convert_input(&image_result(Some(TOOL_USE_ID)), true, MODEL),
            convert_input(&image_result(None), true, MODEL),
            "{LINK_ON_THE_WIRE}"
        );
    }

    #[test]
    fn convert_input_blank_tool_result_gets_marker() {
        let messages = vec![Message {
            role: Role::User,
            content: vec![ContentBlock::tool_result("tc_1", "", false)].into(),
            ..Default::default()
        }];

        let input = convert_input(&messages, false, MODEL);
        assert_eq!(input[0]["type"], "function_call_output");
        assert_eq!(input[0]["output"], crate::types::EMPTY_RESPONSE_MARKER);
    }

    #[tokio::test]
    async fn parse_sse_reasoning_text_delta() {
        let sse = "\
event: response.output_item.added\n\
data: {\"output_index\":0,\"item\":{\"id\":\"rs_1\",\"type\":\"reasoning\",\"summary\":[],\"content\":[],\"encrypted_content\":\"\",\"status\":\"in_progress\"}}\n\
\n\
event: response.reasoning_text.delta\n\
data: {\"delta\":\"Let me think\"}\n\
\n\
event: response.reasoning_text.delta\n\
data: {\"delta\":\" about this\"}\n\
\n\
event: response.output_item.added\n\
data: {\"output_index\":1,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"status\":\"in_progress\",\"content\":[],\"role\":\"assistant\"}}\n\
\n\
event: response.output_text.delta\n\
data: {\"delta\":\"Hello world\"}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":100,\"output_tokens\":20,\"input_tokens_details\":{\"cached_tokens\":10},\"output_tokens_details\":{\"reasoning_tokens\":5}}}}\n\
\n";

        let (resp, events) = run_sse(sse).await;
        let resp = resp.unwrap();

        assert_eq!(resp.usage.input, 90);
        assert_eq!(resp.usage.output, 20);
        assert_eq!(resp.usage.cache_read, 10);

        assert_eq!(resp.message.content.len(), 2);
        assert!(
            matches!(&resp.message.content[0], ContentBlock::Thinking { thinking, reasoning_id, .. } if thinking == "Let me think about this" && reasoning_id.as_deref() == Some("rs_1"))
        );
        assert!(
            matches!(&resp.message.content[1], ContentBlock::Text { text } if text == "Hello world")
        );

        let thinking_deltas: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::ThinkingDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(thinking_deltas, vec!["Let me think", " about this"]);

        let text_deltas: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text_deltas, vec!["Hello world"]);
    }

    #[tokio::test]
    async fn parse_sse_reasoning_summary_text_delta() {
        let sse = "\
event: response.reasoning_summary_text.delta\n\
data: {\"delta\":\"Summary part\"}\n\
\n\
event: response.output_text.delta\n\
data: {\"delta\":\"Answer\"}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\
\n";

        let (resp, events) = run_sse(sse).await;
        let resp = resp.unwrap();

        assert!(
            matches!(&resp.message.content[0], ContentBlock::Thinking { thinking, .. } if thinking == "Summary part")
        );

        let thinking_deltas: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::ThinkingDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(thinking_deltas, vec!["Summary part"]);
    }

    #[tokio::test]
    async fn parse_sse_reasoning_only_no_text() {
        let sse = "\
event: response.reasoning_text.delta\n\
data: {\"delta\":\"Thinking only\"}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5,\"output_tokens_details\":{\"reasoning_tokens\":5}}}}\n\
\n";

        let (resp, _) = run_sse(sse).await;
        let resp = resp.unwrap();

        assert_eq!(resp.message.content.len(), 1);
        assert!(
            matches!(&resp.message.content[0], ContentBlock::Thinking { thinking, .. } if thinking == "Thinking only")
        );
        assert_eq!(resp.usage.output, 5);
    }

    #[tokio::test]
    async fn parse_sse_malformed_tool_json_keeps_the_error_for_dispatch() {
        let sse = "\
event: response.output_item.added\n\
data: {\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"bash\"}}\n\
\n\
event: response.function_call_arguments.delta\n\
data: {\"delta\":\"{broken\"}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\
\n";

        let (resp, _) = run_sse(sse).await;
        let resp = resp.unwrap();
        let tools: Vec<_> = resp.message.tool_uses_with_input_errors().collect();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].1, "bash");
        assert_eq!(*tools[0].2, Value::Object(Default::default()));
        assert!(
            tools[0].3.is_some_and(|e| e.contains("line 1")),
            "input error: {:?}",
            tools[0].3
        );
    }

    // llama.cpp's /v1/responses endpoint omits output_index in SSE events
    // (see https://github.com/ggml-org/llama.cpp/issues/20607)

    #[tokio::test]
    async fn parse_sse_tool_call_without_output_index() {
        let sse = "\
event: response.output_item.added\n\
data: {\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"bash\"}}\n\
\n\
event: response.function_call_arguments.delta\n\
data: {\"delta\":\"{\\\"command\\\": \\\"ls\\\"}\"}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":3}}}\n\
\n";

        let (resp, _) = run_sse(sse).await;
        let resp = resp.unwrap();

        let tools: Vec<_> = resp.message.tool_uses().collect();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].0, "c1");
        assert_eq!(tools[0].1, "bash");
        assert_eq!(tools[0].2["command"], "ls");
        assert_eq!(resp.stop_reason, Some(StopReason::ToolUse));
    }

    #[tokio::test]
    async fn parse_sse_sequential_tool_calls_without_output_index() {
        // Simulates llama.cpp streaming two sequential tool calls without output_index
        let sse = "\
event: response.output_item.added\n\
data: {\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"bash\"}}\n\
\n\
event: response.function_call_arguments.delta\n\
data: {\"delta\":\"{\\\"command\\\": \\\"ls\\\"}\"}\n\
\n\
event: response.output_item.done\n\
data: {\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"bash\",\"arguments\":\"{\\\"command\\\": \\\"ls\\\"}\"}}\n\
\n\
event: response.output_item.added\n\
data: {\"item\":{\"type\":\"function_call\",\"call_id\":\"c2\",\"name\":\"read\"}}\n\
\n\
event: response.function_call_arguments.delta\n\
data: {\"delta\":\"{\\\"path\\\": \\\"/tmp\\\"}\"}\n\
\n\
event: response.output_item.done\n\
data: {\"item\":{\"type\":\"function_call\",\"call_id\":\"c2\",\"name\":\"read\",\"arguments\":\"{\\\"path\\\": \\\"/tmp\\\"}\"}}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":3}}}\n\
\n";

        let (resp, _) = run_sse(sse).await;
        let resp = resp.unwrap();

        let tools: Vec<_> = resp.message.tool_uses().collect();
        assert_eq!(tools.len(), 2);
        assert_eq!((tools[0].0, tools[0].1), ("c1", "bash"));
        assert_eq!(tools[0].2["command"], "ls");
        assert_eq!((tools[1].0, tools[1].1), ("c2", "read"));
        assert_eq!(tools[1].2["path"], "/tmp");
    }

    #[tokio::test]
    async fn parse_sse_tool_done_without_output_index_updates_last_acc() {
        // done event without output_index should update the last accumulator
        let sse = "\
event: response.output_item.added\n\
data: {\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"glob\"}}\n\
\n\
event: response.function_call_arguments.delta\n\
data: {\"delta\":\"{\\\"pattern\\\": \\\"*.rs\\\"}\"}\n\
\n\
event: response.output_item.done\n\
data: {\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"glob\",\"arguments\":\"{\\\"pattern\\\": \\\"*.rs\\\", \\\"path\\\": \\\"src\\\"}\"}}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":3}}}\n\
\n";

        let (resp, _) = run_sse(sse).await;
        let resp = resp.unwrap();

        let tools: Vec<_> = resp.message.tool_uses().collect();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].1, "glob");
        assert_eq!(tools[0].2["pattern"], "*.rs");
        assert_eq!(tools[0].2["path"], "src");
    }

    #[tokio::test]
    async fn parse_sse_prompt_progress_events() {
        let sse = "\
event: response.in_progress\n\
data: {\"prompt_progress\":{\"processed\":100,\"total\":1000,\"cache\":50}}\n\
\n\
event: response.in_progress\n\
data: {\"prompt_progress\":{\"processed\":500,\"total\":1000,\"cache\":50}}\n\
\n\
event: response.output_text.delta\n\
data: {\"delta\":\"Hello\"}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":100,\"output_tokens\":10}}}\n\
\n";

        let (_resp, events) = run_sse(sse).await;

        let progress: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                ProviderEvent::PromptProgress {
                    processed,
                    total,
                    cache,
                } => Some((*processed, *total, *cache)),
                _ => None,
            })
            .collect();
        assert_eq!(progress, vec![(100, 1000, 50), (500, 1000, 50)]);
    }

    #[tokio::test]
    async fn parse_sse_done_arguments_as_json_object() {
        let sse = "\
event: response.output_item.added\n\
data: {\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"read\"}}\n\
\n\
event: response.output_item.done\n\
data: {\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"read\",\"arguments\":{\"path\":\"/tmp/file.txt\"}}}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":3}}}
\
\n";

        let (resp, _) = run_sse(sse).await;
        let resp = resp.unwrap();

        let tools: Vec<_> = resp.message.tool_uses().collect();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].1, "read");
        assert_eq!(tools[0].2["path"], "/tmp/file.txt");
    }

    #[tokio::test]
    async fn parse_sse_reasoning_summary_part_added() {
        let sse = "\
event: response.reasoning_summary_part.added\n\
data: {\"id\":\"sp_1\"}\n\
\n\
event: response.reasoning_summary_text.delta\n\
data: {\"delta\":\"First part\"}\n\
\n\
event: response.reasoning_summary_part.added\n\
data: {\"id\":\"sp_2\"}\n\
\n\
event: response.reasoning_summary_text.delta\n\
data: {\"delta\":\"Second part\"}\n\
\n\
event: response.output_text.delta\n\
data: {\"delta\":\"Answer\"}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\
\n";

        let (resp, events) = run_sse(sse).await;
        let resp = resp.unwrap();
        let thinking = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::ThinkingDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();

        const EXPECTED: &str = "First part\n\nSecond part";
        assert_eq!(thinking, EXPECTED);
        assert!(
            matches!(&resp.message.content[0], ContentBlock::Thinking { thinking, .. } if thinking == EXPECTED)
        );
    }

    #[tokio::test]
    async fn parse_sse_delta_arguments_as_json_object() {
        let sse = "\
event: response.output_item.added\n\
data: {\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"grep\"}}\n\
\n\
event: response.function_call_arguments.delta\n\
data: {\"delta\":{\"pattern\":\"TODO\",\"path\":\"src\"}}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":3}}}
\
\n";

        let (resp, _) = run_sse(sse).await;
        let resp = resp.unwrap();

        let tools: Vec<_> = resp.message.tool_uses().collect();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].1, "grep");
        assert_eq!(tools[0].2["pattern"], "TODO");
        assert_eq!(tools[0].2["path"], "src");
    }

    #[tokio::test]
    async fn parse_sse_done_object_args_overrides_empty_delta() {
        let sse = "\
event: response.output_item.added\n\
data: {\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"edit\"}}\n\
\n\
event: response.output_item.done\n\
data: {\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"edit\",\"arguments\":{\"path\":\"foo.rs\",\"old_string\":\"a\",\"new_string\":\"b\"}}}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":5,\"output_tokens\":3}}}
\
\n";

        let (resp, _) = run_sse(sse).await;
        let resp = resp.unwrap();

        let tools: Vec<_> = resp.message.tool_uses().collect();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].1, "edit");
        assert_eq!(tools[0].2["path"], "foo.rs");
        assert_eq!(tools[0].2["old_string"], "a");
        assert_eq!(tools[0].2["new_string"], "b");
    }

    #[tokio::test]
    async fn parse_sse_no_reasoning_tokens_in_usage() {
        let sse = "\
event: response.output_text.delta\n\
data: {\"delta\":\"Hello\"}\n\
\n\
event: response.completed\n\
data: {\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":100,\"output_tokens\":10,\"input_tokens_details\":{\"cached_tokens\":40}}}}\n\
\n";

        let (resp, _) = run_sse(sse).await;
        let resp = resp.unwrap();

        assert_eq!(resp.usage.input, 60);
        assert_eq!(resp.usage.output, 10);
        assert_eq!(resp.usage.cache_read, 40);
    }
}
