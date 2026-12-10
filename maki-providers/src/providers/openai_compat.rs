use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use futures::TryStreamExt;
use maki_storage::id::MakiId;
use reqwest::header::HeaderMap;
use reqwest::{Client, Method, RequestBuilder};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};

use super::copilot::copilot_usd;
use super::{ResolvedAuth, SseBody, parse_tool_input};
use crate::model::{Model, ModelFamily};
use crate::types::rejects_sampling;
use crate::{
    AgentError, ContentBlock, Message, ProviderEvent, Role, StopReason, StreamResponse,
    ThinkingConfig, TokenUsage,
};

const STREAM_DONE: &str = "[DONE]";
/// `tool_calls[].index` comes straight off the wire; a bogus huge value must
/// not size the accumulator vec.
const MAX_TOOL_CALLS_PER_MESSAGE: usize = 512;
const UNNAMED_TOOL_ID_PREFIX: &str = "maki_unnamed_";
/// How much of the `MakiId` ends up in every minted tool id. Taken off the
/// tail, where the UUIDv7 keeps its random bytes (the head is the timestamp),
/// and kept short so ids stay readable in logs.
const PROCESS_TAG_LEN: usize = 8;
/// The listing every OpenAI compatible API serves, relative to the base URL.
/// Providers with a second catalog pass their own path instead.
pub(crate) const MODELS_PATH: &str = "/models";
/// What a plain openai endpoint takes, and what a declaration that says
/// nothing about it gets.
pub(crate) const DEFAULT_MAX_TOKENS_FIELD: &str = "max_tokens";
static NEXT_UNNAMED_TOOL_ID: AtomicU64 = AtomicU64::new(0);
/// Minted once per process: the counter alone restarts at 0 on every run, so a
/// session resumed with `--continue` would mint ids that already exist in its
/// own transcript.
static PROCESS_TAG: LazyLock<String> = LazyLock::new(|| {
    let id = MakiId::generate().to_string();
    id[id.len() - PROCESS_TAG_LEN..].to_owned()
});
/// Gateways and models that refused the thinking fields maki adds. It lives in
/// a static because providers get rebuilt, on a model switch for example, and
/// each new one would pay for the refusal again. Nothing is saved to disk, so a
/// gateway that learns the fields gets them back after a restart.
static THINKING_REFUSED: Mutex<BTreeSet<(String, String)>> = Mutex::new(BTreeSet::new());

#[derive(Clone)]
pub(crate) struct OpenAiCompatConfig {
    pub slug: Cow<'static, str>,
    pub api_key_env: Cow<'static, str>,
    pub base_url: Cow<'static, str>,
    pub max_tokens_field: Cow<'static, str>,
    pub include_stream_usage: bool,
    pub usage_cost: bool,
    pub provider_name: Cow<'static, str>,
}

impl From<&'static OpenAiCompatConfig> for Cow<'static, OpenAiCompatConfig> {
    fn from(config: &'static OpenAiCompatConfig) -> Self {
        Cow::Borrowed(config)
    }
}

/// For a config assembled at runtime from a provider declaration, which has no
/// `static` to borrow. `std` has no blanket `From<T> for Cow<'_, T>`.
impl From<OpenAiCompatConfig> for Cow<'static, OpenAiCompatConfig> {
    fn from(config: OpenAiCompatConfig) -> Self {
        Cow::Owned(config)
    }
}

pub(crate) struct OpenAiCompatProvider {
    client: Client,
    config: Cow<'static, OpenAiCompatConfig>,
    stream_timeout: Duration,
    /// Env / `providers.toml` override, resolved once at construction. The
    /// static compat default stays the last resort because it can be more
    /// specific than the inventory one (`http://localhost:11434/v1` vs the
    /// bare ollama host). Request-time `auth.base_url` still wins (custom,
    /// local, dynamic).
    resolved_base_url: Option<String>,
}

impl OpenAiCompatProvider {
    pub fn new(
        config: impl Into<Cow<'static, OpenAiCompatConfig>>,
        timeouts: super::Timeouts,
    ) -> Self {
        let config = config.into();
        let resolved_base_url = if config.slug.is_empty() {
            None
        } else {
            let providers = maki_config::providers::ProvidersConfig::load();
            maki_config::providers::configured_base_url(&config.slug, providers.get(&config.slug))
        };
        Self {
            client: super::http_client(timeouts),
            config,
            stream_timeout: timeouts.stream,
            resolved_base_url,
        }
    }

    pub(crate) fn client(&self) -> &Client {
        &self.client
    }

    pub(crate) fn config(&self) -> &OpenAiCompatConfig {
        &self.config
    }

    pub(crate) fn stream_timeout(&self) -> Duration {
        self.stream_timeout
    }

    pub(crate) async fn get_text(
        &self,
        auth: &ResolvedAuth,
        url: &str,
    ) -> Result<String, AgentError> {
        let request = auth.finish(self.client.get(url))?;
        super::ok_text(&self.client, request).await
    }

    pub(crate) async fn post_text(
        &self,
        auth: &ResolvedAuth,
        url: &str,
        content_type: &str,
        body: &[u8],
    ) -> Result<String, AgentError> {
        let request = auth.finish(
            self.client
                .post(url)
                .header("content-type", content_type)
                .body(body.to_vec()),
        )?;
        super::ok_text(&self.client, request).await
    }

    pub fn build_body(
        &self,
        model: &Model,
        messages: &[Message],
        system: &str,
        tools: &Value,
        thinking: ThinkingConfig,
        top_p: Option<f64>,
    ) -> Value {
        let wire_messages = convert_messages(messages, system);
        let wire_tools = convert_tools(tools);

        let mut body = json!({
            "model": model.id,
            "messages": wire_messages,
            "stream": true,
        });
        // OpenAI's reasoning models reject `top_p` whenever reasoning effort
        // is set. Everyone else (deepseek, glm, grok, llama.cpp) takes it
        // alongside thinking, so only the GPT family is gated. A gateway
        // serving recent Claude passes the 400 through.
        if let Some(top_p) = top_p
            && !(thinking.is_enabled() && model.family == ModelFamily::Gpt)
            && !rejects_sampling(&model.id)
        {
            body["top_p"] = json!(top_p);
        }
        if let Some(max_output) = model.output_tokens() {
            body[&*self.config.max_tokens_field] = json!(max_output);
        }
        if self.config.include_stream_usage {
            body["stream_options"] = json!({"include_usage": true});
        }
        if wire_tools.as_array().is_some_and(|a| !a.is_empty()) {
            body["tools"] = wire_tools;
        }
        body
    }

    /// Effective base URL: an auth-supplied value (dynamic/custom providers)
    /// wins, then the construction-time env / `providers.toml` override, then
    /// the static compat default.
    pub(crate) fn base_url(&self, auth: &ResolvedAuth) -> String {
        auth.base_url
            .as_deref()
            .or(self.resolved_base_url.as_deref())
            .unwrap_or(&self.config.base_url)
            .trim_end_matches('/')
            .to_owned()
    }

    /// Sends `body`, whose top-level `thinking_keys` are fields maki added on
    /// its own. There is no way to tell up front which gateways refuse them, so
    /// they go out and a refusal costs one replay without them.
    ///
    /// We only remember the refusal once the replay works. If it fails too,
    /// with a 503 or with a 400 that just happened to name the field, the
    /// fields were not the problem and the next request offers them again.
    pub(crate) async fn stream_with_thinking_retry(
        &self,
        model: &Model,
        headers: &HeaderMap,
        mut body: Value,
        thinking_keys: &[impl AsRef<str> + Sync],
        event_tx: &UnboundedSender<ProviderEvent>,
        auth: &ResolvedAuth,
    ) -> Result<StreamResponse, AgentError> {
        if thinking_keys.is_empty() {
            return self.do_stream(model, headers, &body, event_tx, auth).await;
        }
        let gateway = (self.base_url(auth), model.id.clone());
        let refused_before = THINKING_REFUSED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&gateway);
        if !refused_before {
            match self.do_stream(model, headers, &body, event_tx, auth).await {
                Err(error)
                    if thinking_keys
                        .iter()
                        .any(|key| error.rejects_param(key.as_ref())) =>
                {
                    warn!(
                        base_url = %gateway.0,
                        model = %model.id,
                        %error,
                        "gateway refused the thinking fields, retrying without them. \
                         Declare thinking_fields for this model to choose what is sent"
                    )
                }
                result => return result,
            }
        }
        if let Some(object) = body.as_object_mut() {
            for key in thinking_keys {
                object.remove(key.as_ref());
            }
        }
        let result = self.do_stream(model, headers, &body, event_tx, auth).await;
        if result.is_ok() {
            THINKING_REFUSED
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(gateway);
        }
        result
    }

    fn build_request(&self, method: Method, path: &str, auth: &ResolvedAuth) -> RequestBuilder {
        let base = self.base_url(auth);
        self.client.request(method, format!("{base}{path}"))
    }

    /// Where a declaration's static headers meet maki's and the credentials.
    /// They go over maki's own and under the credentials: no denylist could
    /// say which headers carry a credential (`x-api-key`, `api-key`,
    /// `x-goog-api-key`, ...), so whatever the auth layer wrote stays, key
    /// rotation included.
    pub async fn do_stream(
        &self,
        model: &Model,
        declared_headers: &HeaderMap,
        body: &Value,
        event_tx: &UnboundedSender<ProviderEvent>,
        auth: &ResolvedAuth,
    ) -> Result<StreamResponse, AgentError> {
        let json_body = serde_json::to_vec(body)?;
        let request = auth.finish(
            self.build_request(Method::POST, "/chat/completions", auth)
                .header("content-type", "application/json")
                .headers(declared_headers.clone())
                .body(json_body),
        )?;

        debug!(
            model = %model.id,
            provider = &*self.config.provider_name,
            "sending API request"
        );

        super::ok_sse(&self.client, request, self.stream_timeout, |body| {
            parse_sse(body, event_tx, self.config.usage_cost)
        })
        .await
    }

    /// Parses the `data` array served at `{base}{path}`, keeping the entries
    /// `parse_fn` accepts. `path` is [`MODELS_PATH`] for most providers.
    pub async fn fetch_and_parse_models(
        &self,
        auth: &ResolvedAuth,
        path: &str,
        parse_fn: impl Fn(&Value) -> Option<crate::model::ModelInfo>,
    ) -> Result<Vec<crate::model::ModelInfo>, AgentError> {
        let base = self.base_url(auth);
        let url = format!("{base}{path}");
        let body_text = self.get_text(auth, &url).await?;
        let body: Value = serde_json::from_str(&body_text)?;

        let mut models: Vec<crate::model::ModelInfo> = body["data"]
            .as_array()
            .map(|arr| arr.iter().filter_map(parse_fn).collect())
            .unwrap_or_default();
        models.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(models)
    }

    fn default_model_parser(m: &Value) -> Option<crate::model::ModelInfo> {
        let id = m["id"].as_str()?;
        let context_window = m["context_length"]
            .as_u64()
            .or_else(|| m["max_model_len"].as_u64())
            .or_else(|| m["max_context_length"].as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let max_output_tokens = m["max_tokens"]
            .as_u64()
            .or_else(|| m["max_output_length"].as_u64())
            .and_then(|v| u32::try_from(v).ok());
        let supports_vision = m["input_modalities"]
            .as_array()
            .or_else(|| m["architecture"]["input_modalities"].as_array())
            .map(|mods| mods.iter().any(|v| v.as_str() == Some("image")));
        let pricing = m["pricing"].as_object().and_then(|p| {
            Some(crate::model::ModelPricing::per_million(
                p.get("prompt")?.as_str()?.parse().ok()?,
                p.get("completion")?.as_str()?.parse().ok()?,
                p.get("cache_creation")?
                    .as_str()?
                    .parse::<f64>()
                    .ok()
                    .unwrap_or(0.0),
                p.get("cache_read")?
                    .as_str()?
                    .parse::<f64>()
                    .ok()
                    .unwrap_or(0.0),
            ))
        });
        Some(crate::model::ModelInfo {
            id: id.to_string(),
            context_window,
            max_output_tokens,
            pricing,
            supports_thinking: None,
            supports_vision,
            tier: None,
            provider_info: None,
            extra: None,
            effort: None,
        })
    }

    pub async fn do_list_models(
        &self,
        auth: &ResolvedAuth,
    ) -> Result<Vec<crate::model::ModelInfo>, AgentError> {
        self.fetch_and_parse_models(auth, MODELS_PATH, Self::default_model_parser)
            .await
    }
}

pub fn convert_messages(messages: &[Message], system: &str) -> Vec<Value> {
    let mut out = vec![json!({"role": "system", "content": system})];

    for msg in messages {
        match msg.role {
            Role::User => {
                let mut tool_results = Vec::new();
                let mut text_parts: Vec<&str> = Vec::new();
                let mut image_parts = Vec::new();

                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text } => text_parts.push(text.as_str()),
                        ContentBlock::Image { source } => {
                            image_parts.push(json!({
                                "type": "image_url",
                                "image_url": { "url": source.to_data_url() }
                            }));
                        }
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } => {
                            tool_results.push(json!({
                                "role": "tool",
                                "tool_call_id": tool_use_id,
                                "content": crate::types::non_empty_tool_result(content),
                            }));
                        }
                        ContentBlock::ToolUse { .. }
                        | ContentBlock::Thinking { .. }
                        | ContentBlock::RedactedThinking { .. }
                        | ContentBlock::Unknown(_) => {}
                    }
                }

                // Tool messages must directly follow the assistant's
                // tool_calls, before any user content.
                out.extend(tool_results);
                if !image_parts.is_empty() {
                    let mut parts = image_parts;
                    if !text_parts.is_empty() {
                        parts.push(json!({"type": "text", "text": text_parts.join("\n")}));
                    }
                    out.push(json!({"role": "user", "content": parts}));
                } else if !text_parts.is_empty() {
                    out.push(json!({"role": "user", "content": text_parts.join("\n")}));
                }
            }
            Role::Assistant => {
                let mut text = String::new();
                let mut reasoning_text = String::new();
                let mut tool_calls = Vec::new();

                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text: t } => text.push_str(t),
                        ContentBlock::Thinking { thinking, .. } => {
                            reasoning_text.push_str(thinking);
                        }
                        ContentBlock::ToolUse {
                            id, name, input, ..
                        } => {
                            tool_calls.push(json!({
                                "id": id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": input.to_string(),
                                }
                            }));
                        }
                        ContentBlock::ToolResult { .. }
                        | ContentBlock::Image { .. }
                        | ContentBlock::RedactedThinking { .. }
                        | ContentBlock::Unknown(_) => {}
                    }
                }

                if !text.is_empty() || !tool_calls.is_empty() || !reasoning_text.is_empty() {
                    // Always emit string `content` (""): some OpenAI-compatible
                    // backends (e.g. Cloudflare Workers AI gpt-oss) reject
                    // omitted/null content on assistant tool-call messages.
                    let mut msg_obj = json!({"role": "assistant", "content": text});
                    if !reasoning_text.is_empty() {
                        msg_obj["reasoning_content"] = Value::String(reasoning_text);
                    }
                    if !tool_calls.is_empty() {
                        msg_obj["tool_calls"] = Value::Array(tool_calls);
                    }
                    out.push(msg_obj);
                }
            }
        }
    }

    out
}

/// A tool can reach us without a usable `input_schema`. Dropping it would take
/// the tool away from the model behind its back, and `{}` makes strict providers
/// (MiniMax, Kimi) reject the whole request, so it ships a schema that takes no
/// arguments.
pub(crate) fn tool_parameters(tool: &Value) -> Value {
    match tool.get("input_schema") {
        Some(schema) if schema.is_object() => schema.clone(),
        _ => json!({"type": "object", "properties": {}, "additionalProperties": true}),
    }
}

pub fn convert_tools(anthropic_tools: &Value) -> Value {
    let Some(tools) = anthropic_tools.as_array() else {
        return json!([]);
    };

    Value::Array(
        tools
            .iter()
            .filter_map(|t| {
                Some(json!({
                    "type": "function",
                    "function": {
                        "name": t.get("name")?,
                        "description": t.get("description")?,
                        "parameters": tool_parameters(t),
                    }
                }))
            })
            .collect(),
    )
}

#[derive(Deserialize)]
struct ToolCallDelta {
    index: usize,
    id: Option<String>,
    function: Option<FunctionDelta>,
}

#[derive(Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct ChunkDelta {
    content: Option<ContentDelta>,
    reasoning_content: Option<String>,
    /// vLLM sends `reasoning` instead of `reasoning_content`, and AxonHub
    /// sends both, so a serde alias would fail on the duplicate field.
    reasoning: Option<String>,
    tool_calls: Option<Vec<ToolCallDelta>>,
}

#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum ContentDelta {
    Array(Vec<ContentDeltaPart>),
    String(String),
}

#[derive(Deserialize, Debug)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ContentDeltaPart {
    Text { text: String },
    Thinking { thinking: Vec<ThinkingDelta> },
}

#[derive(Deserialize, Debug)]
#[serde(untagged)]
enum ThinkingDelta {
    Block(ThinkingDeltaBlock),
    String(String),
}

#[derive(Deserialize, Debug)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ThinkingDeltaBlock {
    Text { text: String },
}

#[derive(Deserialize)]
struct ChunkChoice {
    delta: Option<ChunkDelta>,
    #[serde(default)]
    message: Option<ChunkDelta>,
    finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
struct PromptTokensDetails {
    #[serde(default, deserialize_with = "null_as_default")]
    cached_tokens: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    cache_write_tokens: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    cache_creation_tokens: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    cache_creation_input_tokens: u64,
}

impl PromptTokensDetails {
    fn cache_write(&self) -> u64 {
        self.cache_write_tokens
            .max(self.cache_creation_tokens)
            .max(self.cache_creation_input_tokens)
    }
}

#[derive(Deserialize, Default)]
struct CacheCreationBreakdown {
    #[serde(default, deserialize_with = "null_as_default")]
    ephemeral_5m_input_tokens: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    ephemeral_1h_input_tokens: u64,
}

impl CacheCreationBreakdown {
    fn total(&self) -> u64 {
        self.ephemeral_5m_input_tokens
            .saturating_add(self.ephemeral_1h_input_tokens)
    }
}

#[derive(Deserialize, Default)]
struct OpenCodeTokens {
    #[serde(default, deserialize_with = "null_as_default")]
    cache_write_5m: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    cache_write_1h: u64,
}

impl OpenCodeTokens {
    fn cache_write(&self) -> u64 {
        self.cache_write_5m.saturating_add(self.cache_write_1h)
    }
}

#[derive(Deserialize, Default)]
struct OpenCodeUsage {
    #[serde(default)]
    tokens: Option<OpenCodeTokens>,
}

#[derive(Deserialize)]
struct ChunkUsage {
    #[serde(default, deserialize_with = "null_as_default")]
    prompt_tokens: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    completion_tokens: u64,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    /// DeepSeek reports cache hits here instead of `prompt_tokens_details`.
    #[serde(default, deserialize_with = "null_as_default")]
    prompt_cache_hit_tokens: u64,
    /// Claude-style proxies put reads/writes on `usage` itself.
    #[serde(default, deserialize_with = "null_as_default")]
    cache_read_input_tokens: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    cache_creation_input_tokens: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    cache_write_tokens: u64,
    #[serde(default)]
    cache_creation: Option<CacheCreationBreakdown>,
    /// OpenCode Go/Zen reports writes under `opencode.tokens`.
    #[serde(default)]
    opencode: Option<OpenCodeUsage>,
    /// What the request billed, which routers like OpenRouter attach to usage.
    #[serde(default, deserialize_with = "lenient_cost")]
    cost: Option<f64>,
}

impl ChunkUsage {
    fn cache_read(&self) -> u64 {
        let details = self
            .prompt_tokens_details
            .as_ref()
            .map_or(0, |d| d.cached_tokens);
        details
            .max(self.prompt_cache_hit_tokens)
            .max(self.cache_read_input_tokens)
    }

    fn cache_creation(&self) -> u64 {
        let details = self
            .prompt_tokens_details
            .as_ref()
            .map_or(0, PromptTokensDetails::cache_write);
        let opencode = self
            .opencode
            .as_ref()
            .and_then(|o| o.tokens.as_ref())
            .map_or(0, OpenCodeTokens::cache_write);
        let breakdown = self
            .cache_creation
            .as_ref()
            .map_or(0, CacheCreationBreakdown::total);
        details
            .max(opencode)
            .max(self.cache_creation_input_tokens)
            .max(self.cache_write_tokens)
            .max(breakdown)
    }
}

/// Gateways sometimes send `null` for a token count. `#[serde(default)]` alone
/// only covers a missing key; a present null would otherwise drop the chunk.
fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// No standard covers `cost`, so a gateway may quote it as a string or in a
/// shape we have never seen. A chunk we cannot parse is dropped whole, and this
/// is the chunk carrying the turn's token counts, so reading the price has to
/// be allowed to fail on its own.
fn lenient_cost<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    Ok(match Option::<Value>::deserialize(deserializer)? {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.parse().ok(),
        _ => None,
    })
}

#[derive(Deserialize)]
struct SseChunk {
    #[serde(default)]
    choices: Vec<ChunkChoice>,
    usage: Option<ChunkUsage>,
    copilot_usage: Option<Value>,
}

struct ToolAccumulator {
    id: String,
    name: String,
    arguments: String,
}

impl ToolAccumulator {
    /// Plenty of providers never send a tool call id, so we hand out our own the
    /// moment the call shows up instead of at the end of the stream, which is
    /// what lets `ToolUseStart` carry an id the agent can match against the
    /// finished call. The counter is process wide because a parent turn and a
    /// subagent turn stream side by side, and numbering per response had both of
    /// them mint `maki_unnamed_0`. The per-process tag extends that uniqueness
    /// across runs, so resuming a session cannot re-mint an id its transcript
    /// already carries.
    fn new() -> Self {
        Self {
            id: format!(
                "{UNNAMED_TOOL_ID_PREFIX}{}_{}",
                *PROCESS_TAG,
                NEXT_UNNAMED_TOOL_ID.fetch_add(1, Ordering::Relaxed)
            ),
            name: String::new(),
            arguments: String::new(),
        }
    }
}

/// The text and reasoning streamed so far. The leading whitespace some models
/// open their answer with is trimmed off its first delta.
#[derive(Default)]
pub(crate) struct StreamedText {
    text: String,
    pub(crate) reasoning: String,
    pub(crate) reasoning_id: Option<String>,
    text_started: bool,
}

impl StreamedText {
    pub(crate) fn push_text(
        &mut self,
        delta: String,
        event_tx: &UnboundedSender<ProviderEvent>,
    ) -> Result<(), AgentError> {
        if delta.is_empty() {
            return Ok(());
        }
        let delta = if self.text_started {
            delta
        } else {
            self.text_started = true;
            delta.trim_start().to_owned()
        };
        if !delta.is_empty() {
            self.text.push_str(&delta);
            event_tx.send(ProviderEvent::TextDelta { text: delta })?;
        }
        Ok(())
    }

    pub(crate) fn push_reasoning(
        &mut self,
        delta: String,
        event_tx: &UnboundedSender<ProviderEvent>,
    ) -> Result<(), AgentError> {
        if !delta.is_empty() {
            self.reasoning.push_str(&delta);
            event_tx.send(ProviderEvent::ThinkingDelta { text: delta })?;
        }
        Ok(())
    }

    pub(crate) fn into_blocks(self) -> Vec<ContentBlock> {
        let mut blocks = Vec::new();
        if !self.reasoning.is_empty() {
            blocks.push(ContentBlock::Thinking {
                thinking: self.reasoning,
                signature: None,
                reasoning_id: self.reasoning_id,
                progress_update: false,
            });
        }
        if !self.text.is_empty() {
            blocks.push(ContentBlock::Text { text: self.text });
        }
        blocks
    }
}

pub(crate) fn assistant_response(
    content: Vec<ContentBlock>,
    usage: TokenUsage,
    stop_reason: Option<StopReason>,
) -> StreamResponse {
    StreamResponse {
        message: Message {
            role: Role::Assistant,
            content,
            ..Default::default()
        },
        usage,
        stop_reason,
        ..Default::default()
    }
}

pub async fn parse_sse(
    mut events: SseBody,
    event_tx: &UnboundedSender<ProviderEvent>,
    usage_cost: bool,
) -> Result<StreamResponse, AgentError> {
    let mut streamed = StreamedText::default();
    let mut tool_accumulators: Vec<ToolAccumulator> = Vec::new();
    let mut usage = TokenUsage::default();
    let mut stop_reason: Option<StopReason> = None;

    while let Some(event) = events.try_next().await? {
        let Some(data) = event.data.as_deref().map(str::trim) else {
            continue;
        };

        if data == STREAM_DONE {
            break;
        }

        if data.contains("\"error\"")
            && let Ok(ev) = serde_json::from_str::<super::SseErrorPayload>(data)
        {
            warn!(error_type = %ev.error.r#type, message = %ev.error.message, "SSE error in stream");
            return Err(ev.into_agent_error());
        }

        let chunk: SseChunk = match serde_json::from_str(data) {
            Ok(c) => c,
            Err(e) => {
                warn!(error = %e, raw_sse = %data, "failed to parse SSE chunk");
                continue;
            }
        };

        if let Some(u) = chunk.usage {
            let cached = u.cache_read();
            let cache_creation = u.cache_creation();
            usage = TokenUsage {
                input: u
                    .prompt_tokens
                    .saturating_sub(cached)
                    .saturating_sub(cache_creation),
                output: u.completion_tokens,
                cache_read: cached,
                cache_creation,
                cost: u
                    .cost
                    .filter(|_| usage_cost)
                    .or_else(|| chunk.copilot_usage.as_ref().and_then(copilot_usd)),
            };
        }

        let Some(choice) = chunk.choices.into_iter().next() else {
            continue;
        };

        if let Some(reason) = choice.finish_reason {
            stop_reason = Some(StopReason::from_openai(&reason));
        }

        let Some(delta) = choice.delta.or(choice.message) else {
            continue;
        };

        if let Some(reasoning) = [delta.reasoning_content, delta.reasoning]
            .into_iter()
            .flatten()
            .find(|s| !s.is_empty())
        {
            streamed.push_reasoning(reasoning, event_tx)?;
        }

        match delta.content {
            Some(ContentDelta::String(content)) => streamed.push_text(content, event_tx)?,
            Some(ContentDelta::Array(content_array)) => {
                for part in content_array {
                    match part {
                        ContentDeltaPart::Thinking { thinking } => {
                            for thinking_block in thinking {
                                let content = match thinking_block {
                                    ThinkingDelta::Block(ThinkingDeltaBlock::Text {
                                        text: content_str,
                                    }) => content_str,
                                    ThinkingDelta::String(content_str) => content_str,
                                };
                                streamed.push_reasoning(content, event_tx)?;
                            }
                        }
                        ContentDeltaPart::Text { text } => {
                            streamed.push_text(text, event_tx)?;
                        }
                    }
                }
            }
            _ => {}
        }

        if let Some(tc_deltas) = delta.tool_calls {
            for tc in tc_deltas {
                if tc.index >= MAX_TOOL_CALLS_PER_MESSAGE {
                    warn!(index = tc.index, "ignoring out-of-range tool call index");
                    continue;
                }
                while tool_accumulators.len() <= tc.index {
                    tool_accumulators.push(ToolAccumulator::new());
                }
                let acc = &mut tool_accumulators[tc.index];
                let was_unnamed = acc.name.is_empty();
                // An "" id off the wire is no id at all, and it must not wipe ours.
                if let Some(id) = tc.id.filter(|id| !id.is_empty()) {
                    acc.id = id;
                }
                // GLM-5.2 via Mistral sends "" names in subsequent chunks; skip to keep the accumulated name.
                if let Some(func) = tc.function {
                    if let Some(name) = func.name
                        && !name.is_empty()
                    {
                        acc.name = name;
                    }
                    if let Some(args) = func.arguments {
                        acc.arguments.push_str(&args);
                    }
                }
                if was_unnamed && !acc.name.is_empty() {
                    event_tx.send(ProviderEvent::ToolUseStart {
                        id: acc.id.clone(),
                        name: acc.name.clone(),
                    })?;
                }
            }
        }
    }

    let mut content_blocks = streamed.into_blocks();

    for acc in tool_accumulators {
        let name = if acc.name.is_empty() {
            warn!(id = %acc.id, raw_args = %acc.arguments, "provider sent empty tool_use name; substituting placeholder");
            "maki_unknown_tool".to_owned()
        } else {
            acc.name
        };
        let block = match parse_tool_input(&name, &acc.arguments) {
            Ok(input) => ContentBlock::tool_use(acc.id, name, input),
            Err(error) => ContentBlock::invalid_tool_use(acc.id, name, error),
        };
        content_blocks.push(block);
    }

    Ok(assistant_response(content_blocks, usage, stop_reason))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::iter;
    use std::sync::Arc;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    use crate::headers::parse_headers;
    use crate::model::{FactSources, Model, ModelPricing, ModelTier};
    use crate::providers::wire_fixture::{SYSTEM, tool_load_turn, tools};
    use crate::test_support::{Canned, serve, sse_body};

    const TEST_STREAM_TIMEOUT: Duration = Duration::from_secs(300);
    const FIREWORKS_BASE: &str = "https://api.fireworks.ai/inference/v1";
    const FIREWORKS_BASE_WITH_SLASH: &str = "https://api.fireworks.ai/inference/v1/";
    const FIREWORKS_CHAT_URL: &str = "https://api.fireworks.ai/inference/v1/chat/completions";
    const UNUSED_BASE: &str = "https://unused.example/v2/";
    const MODELS_URL_PATH: &str = "/v1/models";
    const MODEL_ID: &str = "test-model";
    const ACCEPT_HEADER: &str = "accept";
    const ACCEPT_ENCODING_HEADER: &str = "accept-encoding";
    const USER_AGENT_HEADER: &str = "user-agent";
    const ANY_MEDIA_TYPE: &str = "*/*";
    const GZIP: &str = "gzip";
    const DEFLATE: &str = "deflate";
    const ENCODINGS_ARE_RECORDED: &str =
        "the goldens pin accept-encoding with gzip and deflate, so both have to stay on";
    const MODELS_SCRIPT: &[Canned] = &[Canned::at(
        MODELS_URL_PATH,
        Canned::json(200, r#"{"data":[{"id":"test-model"}]}"#),
    )];
    const REJECTED_SCRIPT: &[Canned] = &[Canned::json(400, r#"{"error":{"message":"rejected"}}"#)];
    const DECLARED_AGENT: &str = "declared-agent";
    const CREDENTIAL_AGENT: &str = "credential-agent";
    const COUNTS_SURVIVE_A_BAD_COST: &str =
        "a price we cannot read must not take the token counts down with it";
    const TOOL_NAME: &str = "word_count";
    const TOOL_DESCRIPTION: &str = "Count words.";
    const TOOL_MUST_SURVIVE: &str = "a tool without a schema still belongs in the request";
    const RESPONSES: usize = 2;
    const TOOLS_PER_RESPONSE: usize = 2;
    const TWO_UNNAMED_TOOL_CALLS_SSE: &str = "\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"read\",\"arguments\":\"{}\"}},{\"index\":1,\"function\":{\"name\":\"glob\",\"arguments\":\"{}\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"finish_reason\":\"tool_calls\",\"delta\":{}}]}\n\
\n\
data: [DONE]\n\n";
    const IDS_MUST_DIFFER: &str =
        "two turns streaming at once must not land on the same synthetic id";
    const PENDING_ID_MUST_MATCH: &str =
        "the id streamed as the call starts must match the finished tool call";
    const PREFIX_MUST_SURVIVE: &str = "everything that recognises a minted id keys off the prefix";
    const TAG_MUST_BE_PER_PROCESS: &str =
        "the tag separates runs of the same session, so it is stable within a process";

    #[test_case(json!({"name": TOOL_NAME, "description": TOOL_DESCRIPTION}) ; "missing_schema")]
    #[test_case(json!({"name": TOOL_NAME, "description": TOOL_DESCRIPTION, "input_schema": null}) ; "null_schema")]
    fn convert_tools_defaults_missing_parameters(tool: Value) {
        let function = &convert_tools(&json!([tool]))[0]["function"];
        assert_eq!(function["name"], json!(TOOL_NAME), "{TOOL_MUST_SURVIVE}");
        assert_eq!(
            function["parameters"],
            json!({"type": "object", "properties": {}, "additionalProperties": true})
        );
    }

    #[test]
    fn default_model_parser_reads_context_and_output_length() {
        let m = json!({"id": "m", "context_length": 524_288, "max_output_length": 65_536});
        let info = OpenAiCompatProvider::default_model_parser(&m).unwrap();
        assert_eq!(info.context_window, Some(524_288));
        assert_eq!(info.max_output_tokens, Some(65_536));
    }

    #[test]
    fn default_model_parser_missing_pricing_stays_none() {
        let info = OpenAiCompatProvider::default_model_parser(&json!({"id": "m"})).unwrap();
        assert!(info.pricing.is_none());
    }

    #[test_case(json!({"id": "m", "input_modalities": ["text", "image"]}), Some(true) ; "image_modality_enables_vision")]
    #[test_case(json!({"id": "m", "input_modalities": ["text"]}), Some(false) ; "text_only_disables_vision")]
    #[test_case(json!({"id": "m", "architecture": {"input_modalities": ["text"]}}), Some(false) ; "nested_text_only_disables_vision")]
    #[test_case(json!({"id": "m", "architecture": {"input_modalities": ["text", "image"]}}), Some(true) ; "nested_image_modality_enables_vision")]
    #[test_case(json!({"id": "m"}), None ; "missing_modalities_stays_unknown")]
    fn default_model_parser_vision_flag(m: Value, expected: Option<bool>) {
        let info = OpenAiCompatProvider::default_model_parser(&m).unwrap();
        assert_eq!(info.supports_vision, expected);
    }

    #[tokio::test]
    async fn parse_sse_text_and_usage() {
        let sse = "\
data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"content\":\" world\"}}]}\n\
\n\
data: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":10,\"prompt_tokens_details\":{\"cached_tokens\":40}}}\n\
\n\
data: [DONE]\n\n";

        let (tx, mut rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

        assert_eq!(resp.usage.input, 60);
        assert_eq!(resp.usage.output, 10);
        assert_eq!(resp.usage.cache_read, 40);
        assert_eq!(resp.stop_reason, Some(StopReason::EndTurn));
        assert!(
            matches!(&resp.message.content[0], ContentBlock::Text { text } if text == "Hello world")
        );
        assert!(!resp.message.has_tool_calls());

        let mut deltas = Vec::new();
        while let Ok(e) = rx.try_recv() {
            if let ProviderEvent::TextDelta { text } = e {
                deltas.push(text);
            }
        }
        assert_eq!(deltas, vec!["Hello", " world"]);
    }

    #[tokio::test]
    async fn parse_sse_deepseek_cache_hit_tokens() {
        let sse = "\
data: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":10,\"prompt_cache_hit_tokens\":80,\"prompt_cache_miss_tokens\":20}}\n\
\n\
data: [DONE]\n\n";

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

        assert_eq!(resp.usage.input, 20);
        assert_eq!(resp.usage.cache_read, 80);
        assert_eq!(resp.usage.output, 10);
    }

    #[test_case("cache_write_tokens" ; "canonical")]
    #[test_case("cache_creation_tokens" ; "cache_creation_tokens")]
    #[test_case("cache_creation_input_tokens" ; "cache_creation_input_tokens")]
    #[tokio::test]
    async fn parse_sse_cache_writes_are_not_fresh_input(write_field: &str) {
        let sse = format!(
            "data: {{\"choices\":[{{\"finish_reason\":\"stop\",\"delta\":{{}}}}],\"usage\":{{\"prompt_tokens\":292765,\"completion_tokens\":6080,\"prompt_tokens_details\":{{\"cached_tokens\":250368,\"{write_field}\":42304}}}}}}\n\ndata: [DONE]\n\n"
        );

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

        assert_eq!(resp.usage.input, 93);
        assert_eq!(resp.usage.cache_read, 250368);
        assert_eq!(resp.usage.cache_creation, 42304);
        assert_eq!(resp.usage.output, 6080);
    }

    #[tokio::test]
    async fn parse_sse_opencode_cache_writes_from_sibling_tokens() {
        let sse = "\
data: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":41054,\"completion_tokens\":22,\"prompt_tokens_details\":{\"cached_tokens\":40970},\"opencode\":{\"tokens\":{\"cache_write_5m\":81,\"cache_write_1h\":0}}}}\n\
\n\
data: [DONE]\n\n";

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

        assert_eq!(resp.usage.input, 3);
        assert_eq!(resp.usage.cache_read, 40970);
        assert_eq!(resp.usage.cache_creation, 81);
        assert_eq!(resp.usage.output, 22);
    }

    #[tokio::test]
    async fn parse_sse_opencode_and_details_writes_take_max() {
        let sse = "\
data: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":200,\"completion_tokens\":1,\"prompt_tokens_details\":{\"cached_tokens\":100,\"cache_write_tokens\":50},\"opencode\":{\"tokens\":{\"cache_write_5m\":40,\"cache_write_1h\":0}}}}\n\
\n\
data: [DONE]\n\n";

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

        assert_eq!(resp.usage.input, 50);
        assert_eq!(resp.usage.cache_read, 100);
        assert_eq!(resp.usage.cache_creation, 50);
    }

    #[tokio::test]
    async fn parse_sse_duplicate_write_spellings_take_max() {
        let sse = "\
data: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":200,\"completion_tokens\":1,\"prompt_tokens_details\":{\"cached_tokens\":100,\"cache_write_tokens\":50,\"cache_creation_input_tokens\":40}}}\n\
\n\
data: [DONE]\n\n";

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

        assert_eq!(resp.usage.input, 50);
        assert_eq!(resp.usage.cache_read, 100);
        assert_eq!(resp.usage.cache_creation, 50);
    }

    #[tokio::test]
    async fn parse_sse_null_token_fields_do_not_drop_usage() {
        let sse = "\
data: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":10,\"prompt_tokens_details\":{\"cached_tokens\":null,\"cache_write_tokens\":null},\"prompt_cache_hit_tokens\":80}}\n\
\n\
data: [DONE]\n\n";

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

        assert_eq!(resp.usage.input, 20);
        assert_eq!(resp.usage.cache_read, 80);
        assert_eq!(resp.usage.cache_creation, 0);
        assert_eq!(resp.usage.output, 10);
    }

    #[tokio::test]
    async fn parse_sse_top_level_claude_cache_fields() {
        let sse = "\
data: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":200,\"completion_tokens\":5,\"cache_read_input_tokens\":120,\"cache_creation_input_tokens\":50}}\n\
\n\
data: [DONE]\n\n";

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

        assert_eq!(resp.usage.input, 30);
        assert_eq!(resp.usage.cache_read, 120);
        assert_eq!(resp.usage.cache_creation, 50);
        assert_eq!(resp.usage.output, 5);
    }

    #[tokio::test]
    async fn parse_sse_top_level_cache_creation_breakdown() {
        let sse = "\
data: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":200,\"completion_tokens\":5,\"cache_read_input_tokens\":100,\"cache_creation\":{\"ephemeral_5m_input_tokens\":30,\"ephemeral_1h_input_tokens\":20}}}\n\
\n\
data: [DONE]\n\n";

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

        assert_eq!(resp.usage.input, 50);
        assert_eq!(resp.usage.cache_read, 100);
        assert_eq!(resp.usage.cache_creation, 50);
        assert_eq!(resp.usage.output, 5);
    }

    /// OpenRouter quotes the bill on the same chunk as the token counts, so the
    /// counts have to come through whatever it says the price is.
    #[test_case(json!(0.00045), true, Some(0.00045)   ; "number")]
    #[test_case(json!("0.00045"), true, Some(0.00045) ; "quoted_number")]
    #[test_case(json!(67807), false, None             ; "ignored_when_disabled")]
    #[test_case(json!("free"), true, None             ; "unparsable_string")]
    #[test_case(json!({"usd": 0.00045}), true, None   ; "unknown_shape")]
    #[test_case(json!(null), true, None               ; "null")]
    #[tokio::test]
    async fn parse_sse_cost_from_usage(cost: Value, usage_cost: bool, expected: Option<f64>) {
        let chunk = json!({
            "choices": [{"finish_reason": "stop", "delta": {}}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 10, "cost": cost},
        });
        let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, usage_cost)
            .await
            .unwrap();

        assert_eq!(resp.usage.input, 100, "{COUNTS_SURVIVE_A_BAD_COST}");
        assert_eq!(resp.usage.output, 10, "{COUNTS_SURVIVE_A_BAD_COST}");
        assert_eq!(resp.usage.cost, expected);
    }

    const COPILOT_NANO_AIU: u64 = 375_000;
    const COPILOT_USD: f64 = 0.00000375;

    #[test_case(json!({"total_nano_aiu": COPILOT_NANO_AIU}), Some(COPILOT_USD) ; "billed")]
    #[test_case(json!({"token_details": []}), None ; "no_total")]
    #[test_case(json!({"total_nano_aiu": COPILOT_NANO_AIU as f64}), Some(COPILOT_USD) ; "float_total")]
    #[test_case(json!({"total_nano_aiu": "375000"}), None ; "string_total")]
    #[test_case(json!("billed"), None ; "not_an_object")]
    #[tokio::test]
    async fn parse_sse_copilot_usage_prices_the_turn(copilot_usage: Value, cost: Option<f64>) {
        let chunk = json!({
            "choices": [{"finish_reason": "stop", "delta": {}}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 10},
            "copilot_usage": copilot_usage,
        });
        let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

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
        assert_eq!(resp.stop_reason, Some(StopReason::EndTurn));
    }

    #[tokio::test]
    async fn parse_sse_reasoning_and_content() {
        let sse = "\
data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Let me think\"}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"...\"}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\
\n\
data: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\
\n\
data: [DONE]\n\n";

        let (tx, mut rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

        assert!(
            matches!(&resp.message.content[0], ContentBlock::Thinking { thinking, .. } if thinking == "Let me think...")
        );
        assert!(matches!(&resp.message.content[1], ContentBlock::Text { text } if text == "Hello"));

        let mut thinking = Vec::new();
        let mut text_deltas = Vec::new();
        while let Ok(e) = rx.try_recv() {
            match e {
                ProviderEvent::ThinkingDelta { text } => thinking.push(text),
                ProviderEvent::TextDelta { text } => text_deltas.push(text),
                ProviderEvent::ProgressUpdate { .. }
                | ProviderEvent::ToolUseStart { .. }
                | ProviderEvent::PromptProgress { .. } => {}
            }
        }
        assert_eq!(thinking, vec!["Let me think", "..."]);
        assert_eq!(text_deltas, vec!["Hello"]);
    }

    #[test_case(r#"{"reasoning_content":"think","reasoning":"ignored"}"#; "prefers_reasoning_content")]
    #[test_case(r#"{"reasoning":"think"}"#; "reasoning_only")]
    #[test_case(r#"{"reasoning_content":"","reasoning":"think"}"#; "empty_reasoning_content_falls_back")]
    #[tokio::test]
    async fn parse_sse_proxy_reasoning_variants(delta: &str) {
        let sse = format!("data: {{\"choices\":[{{\"delta\":{delta}}}]}}\n\ndata: [DONE]\n\n");

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

        assert!(
            matches!(&resp.message.content[0], ContentBlock::Thinking { thinking, .. } if thinking == "think")
        );
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Kind {
        Text,
        Reasoning,
    }

    fn owned(deltas: &[(Kind, &str)]) -> Vec<(Kind, String)> {
        deltas
            .iter()
            .map(|&(kind, text)| (kind, text.into()))
            .collect()
    }

    #[test_case(&[(Kind::Text, ""), (Kind::Text, "\n Hi")], &[(Kind::Text, "Hi")], &[(Kind::Text, "Hi")] ; "empty_first_part_keeps_trim")]
    #[test_case(&[(Kind::Text, "  Hi"), (Kind::Text, " there")], &[(Kind::Text, "Hi"), (Kind::Text, " there")], &[(Kind::Text, "Hi there")] ; "only_first_text_delta_trimmed")]
    #[test_case(&[(Kind::Reasoning, " think"), (Kind::Text, "\nHi")], &[(Kind::Reasoning, " think"), (Kind::Text, "Hi")], &[(Kind::Reasoning, " think"), (Kind::Text, "Hi")] ; "reasoning_first_keeps_text_trim")]
    #[tokio::test]
    async fn streamed_text_trims_leading_whitespace_once(
        pushed: &[(Kind, &str)],
        sent: &[(Kind, &str)],
        blocks: &[(Kind, &str)],
    ) {
        let (tx, mut rx) = unbounded_channel();
        let mut streamed = StreamedText::default();
        for &(kind, delta) in pushed {
            match kind {
                Kind::Text => streamed.push_text(delta.into(), &tx),
                Kind::Reasoning => streamed.push_reasoning(delta.into(), &tx),
            }
            .unwrap();
        }

        let events: Vec<_> = iter::from_fn(|| rx.try_recv().ok())
            .map(|event| match event {
                ProviderEvent::TextDelta { text } => (Kind::Text, text),
                ProviderEvent::ThinkingDelta { text } => (Kind::Reasoning, text),
                other => panic!("unexpected event {other:?}"),
            })
            .collect();
        assert_eq!(events, owned(sent));

        let built: Vec<_> = streamed
            .into_blocks()
            .into_iter()
            .map(|block| match block {
                ContentBlock::Text { text } => (Kind::Text, text),
                ContentBlock::Thinking { thinking, .. } => (Kind::Reasoning, thinking),
                other => panic!("unexpected block {other:?}"),
            })
            .collect();
        assert_eq!(built, owned(blocks));
    }

    #[test]
    fn convert_messages_structure() {
        let messages = vec![
            Message::user("hello".to_string()),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Text {
                        text: "thinking...".to_string(),
                    },
                    ContentBlock::tool_use("tc_1", "bash", json!({"command": "ls"})),
                ],
                ..Default::default()
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::tool_result("tc_1", "file.txt", false)],
                ..Default::default()
            },
        ];

        let wire = convert_messages(&messages, "be helpful");

        assert_eq!(wire[0]["role"], "system");
        assert_eq!(wire[0]["content"], "be helpful");
        assert_eq!(wire[1]["role"], "user");
        assert_eq!(wire[1]["content"], "hello");
        assert_eq!(wire[2]["role"], "assistant");
        assert_eq!(wire[2]["content"], "thinking...");
        assert_eq!(wire[2]["tool_calls"][0]["id"], "tc_1");
        assert_eq!(wire[2]["tool_calls"][0]["type"], "function");
        assert_eq!(wire[2]["tool_calls"][0]["function"]["name"], "bash");
        assert_eq!(wire[3]["role"], "tool");
        assert_eq!(wire[3]["tool_call_id"], "tc_1");
        assert_eq!(wire[3]["content"], "file.txt");
    }

    #[test]
    fn convert_messages_assistant_tool_calls_only_has_content() {
        let messages = vec![
            Message::user("list files".to_string()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(
                    "tc_1",
                    "bash",
                    json!({"command": "ls"}),
                )],
                ..Default::default()
            },
        ];

        let wire = convert_messages(&messages, "be helpful");

        assert_eq!(wire[2]["role"], "assistant");
        // `content` must be a present string ("") even with only tool_calls;
        // strict OpenAI-compatible backends reject null/omitted content.
        assert_eq!(wire[2]["content"], "");
        assert_eq!(wire[2]["tool_calls"][0]["function"]["name"], "bash");
    }

    #[test]
    fn convert_tools_structure() {
        let anthropic = json!([{
            "name": "bash",
            "description": "Run a command",
            "input_schema": {
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"]
            }
        }]);

        let openai = convert_tools(&anthropic);
        let tool = &openai[0];
        assert_eq!(tool["type"], "function");
        assert_eq!(tool["function"]["name"], "bash");
        assert_eq!(tool["function"]["description"], "Run a command");
        assert_eq!(tool["function"]["parameters"]["type"], "object");
    }

    #[tokio::test]
    async fn parse_sse_multiple_parallel_tool_calls() {
        let sse = "\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"c2\",\"function\":{\"name\":\"read\",\"arguments\":\"\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"command\\\": \\\"ls\\\"}\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"function\":{\"arguments\":\"{\\\"path\\\": \\\"/tmp\\\"}\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"finish_reason\":\"tool_calls\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":3}}\n\
\n\
data: [DONE]\n\n";

        let (tx, mut rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

        let tools: Vec<_> = resp.message.tool_uses().collect();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].0, "c1");
        assert_eq!(tools[0].1, "bash");
        assert_eq!(tools[0].2["command"], "ls");
        assert_eq!(tools[1].0, "c2");
        assert_eq!(tools[1].1, "read");
        assert_eq!(tools[1].2["path"], "/tmp");
        assert_eq!(resp.stop_reason, Some(StopReason::ToolUse));

        let starts: Vec<_> = iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|e| match e {
                ProviderEvent::ToolUseStart { id, name } => Some((id, name)),
                _ => None,
            })
            .collect();
        assert_eq!(
            starts,
            vec![("c1".into(), "bash".into()), ("c2".into(), "read".into()),]
        );
    }

    #[tokio::test]
    async fn parse_sse_error_payload_returns_err() {
        let sse = "\
data: {\"error\":{\"message\":\"Server overloaded\",\"type\":\"overloaded_error\"}}\n\n";

        let (tx, _rx) = unbounded_channel();
        let err = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap_err();

        match err {
            AgentError::Api {
                status, message, ..
            } => {
                assert_eq!(status, 529);
                assert_eq!(message, "Server overloaded");
            }
            other => panic!("expected Api error, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn parse_sse_empty_tool_id_and_name_get_placeholders() {
        let sse = "\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"tool_calls\\\":[{\\\"tool\\\":\\\"read\\\"}]}\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"finish_reason\":\"tool_calls\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\
\n\
data: [DONE]\n\n";

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

        let tools: Vec<_> = resp.message.tool_uses().collect();
        assert_eq!(tools.len(), 1);
        assert!(!tools[0].0.is_empty(), "id must be non-empty for Bedrock");
        assert!(!tools[0].1.is_empty(), "name must be non-empty for Bedrock");
    }

    #[tokio::test]
    async fn parse_sse_unnamed_tool_ids_never_repeat() {
        let mut minted = Vec::new();
        for _ in 0..RESPONSES {
            let (tx, mut rx) = unbounded_channel();
            let resp = parse_sse(sse_body(TWO_UNNAMED_TOOL_CALLS_SSE.as_bytes()), &tx, false)
                .await
                .unwrap();

            let ids: Vec<String> = resp
                .message
                .tool_uses()
                .map(|(id, _, _)| id.to_owned())
                .collect();
            assert_eq!(ids.len(), TOOLS_PER_RESPONSE);
            let started: Vec<String> = iter::from_fn(|| rx.try_recv().ok())
                .filter_map(|e| match e {
                    ProviderEvent::ToolUseStart { id, .. } => Some(id),
                    _ => None,
                })
                .collect();
            assert_eq!(started, ids, "{PENDING_ID_MUST_MATCH}");
            minted.extend(ids);
        }

        let total = minted.len();
        minted.sort();
        minted.dedup();
        assert_eq!(minted.len(), total, "{IDS_MUST_DIFFER}");
    }

    #[test]
    fn minted_tool_ids_differ_and_carry_the_process_tag() {
        let first = ToolAccumulator::new().id;
        let second = ToolAccumulator::new().id;

        assert_ne!(first, second, "{IDS_MUST_DIFFER}");
        for id in [&first, &second] {
            let tail = id
                .strip_prefix(UNNAMED_TOOL_ID_PREFIX)
                .unwrap_or_else(|| panic!("{PREFIX_MUST_SURVIVE}: {id}"));
            let (tag, counter) = tail.split_once('_').expect("minted ids carry a counter");
            assert_eq!(tag, *PROCESS_TAG, "{TAG_MUST_BE_PER_PROCESS}");
            assert_eq!(tag.len(), PROCESS_TAG_LEN, "{TAG_MUST_BE_PER_PROCESS}");
            assert!(counter.parse::<u64>().is_ok(), "{IDS_MUST_DIFFER}");
        }
    }

    #[tokio::test]
    async fn parse_sse_malformed_tool_json_keeps_the_error_for_dispatch() {
        let sse = "\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"bash\",\"arguments\":\"\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{broken\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"finish_reason\":\"tool_calls\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\
\n\
data: [DONE]\n\n";

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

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

    #[tokio::test]
    async fn parse_sse_empty_name_in_subsequent_chunks_preserves_first_name() {
        // GLM-5.2 via Mistral sends the tool name in the first chunk and "" in
        // subsequent chunks. The accumulated name must not be overwritten.
        let sse = "\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"tc_1\",\"function\":{\"name\":\"read\",\"arguments\":\"\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"\",\"arguments\":\"{\\\"path\\\": \\\"/tmp\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"\",\"arguments\":\"/file\\\"}\"}}]}}]}\n\
\n\
data: {\"choices\":[{\"finish_reason\":\"tool_calls\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\
\n\
data: [DONE]\n\n";

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

        let tools: Vec<_> = resp.message.tool_uses().collect();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].1, "read");
        assert_eq!(tools[0].2["path"], "/tmp/file");
    }

    #[test]
    fn convert_messages_user_with_image() {
        use crate::types::{ImageMediaType, ImageSource};
        use std::sync::Arc;
        let source = ImageSource::new(ImageMediaType::Png, Arc::from("abc123"));
        let msgs = vec![Message::user_with_images("describe".into(), vec![source])];
        let result = convert_messages(&msgs, "system");
        let user = &result[1];
        let content = user["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "image_url");
        assert!(
            content[0]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], "describe");
    }

    #[test]
    fn convert_messages_tool_results_precede_tool_returned_image() {
        use crate::types::{ImageMediaType, ImageSource};
        use std::sync::Arc;
        let msgs = vec![Message {
            role: Role::User,
            content: vec![
                ContentBlock::tool_result("t1", "[image: pic.png 1KB]", false),
                ContentBlock::Image {
                    source: ImageSource::new(ImageMediaType::Png, Arc::from("abc123")),
                },
            ],
            ..Default::default()
        }];
        let result = convert_messages(&msgs, "system");
        assert_eq!(result[1]["role"], "tool");
        assert_eq!(result[1]["tool_call_id"], "t1");
        assert_eq!(result[2]["role"], "user");
        assert_eq!(result[2]["content"][0]["type"], "image_url");
    }

    #[test_case("" ; "empty")]
    #[test_case("  \n " ; "whitespace_only")]
    fn convert_messages_blank_tool_result_gets_marker(blank: &str) {
        let msgs = vec![Message {
            role: Role::User,
            content: vec![ContentBlock::tool_result("t1", blank, false)],
            ..Default::default()
        }];
        let result = convert_messages(&msgs, "system");
        assert_eq!(result[1]["role"], "tool");
        assert_eq!(result[1]["content"], crate::types::EMPTY_RESPONSE_MARKER);
    }

    #[test]
    fn convert_messages_user_text_only_stays_string() {
        let msgs = vec![Message::user("hello".into())];
        let result = convert_messages(&msgs, "system");
        assert!(result[1]["content"].is_string());
    }

    #[test]
    fn convert_messages_assistant_with_reasoning() {
        let messages = vec![Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "Let me think...".into(),
                    signature: None,
                    reasoning_id: None,
                    progress_update: false,
                },
                ContentBlock::Text {
                    text: "Hello".into(),
                },
            ],
            ..Default::default()
        }];
        let wire = convert_messages(&messages, "");
        let asst = &wire[1];
        assert_eq!(asst["role"], "assistant");
        assert_eq!(asst["content"], "Hello");
        assert_eq!(asst["reasoning_content"], "Let me think...");
    }

    #[test]
    fn convert_messages_assistant_reasoning_only() {
        let messages = vec![Message {
            role: Role::Assistant,
            content: vec![ContentBlock::Thinking {
                thinking: "Just thinking...".into(),
                signature: None,
                reasoning_id: None,
                progress_update: false,
            }],
            ..Default::default()
        }];
        let wire = convert_messages(&messages, "");
        let asst = &wire[1];
        assert_eq!(asst["role"], "assistant");
        assert_eq!(asst["reasoning_content"], "Just thinking...");
        assert_eq!(asst["content"], "");
    }

    #[tokio::test]
    async fn parse_sse_empty_stream() {
        let sse = "data: [DONE]\n\n";
        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();
        assert!(resp.message.content.is_empty());
        assert_eq!(resp.usage, TokenUsage::default());
        assert_eq!(resp.stop_reason, None);
    }

    #[tokio::test]
    async fn parse_sse_content_as_array_with_thinking() {
        // Test parsing content as an array with thinking blocks
        let sse = "\
data: {\"choices\":[{\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[{\"type\":\"text\",\"text\":\"Let me think\"}]}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"content\":[{\"type\":\"thinking\",\"thinking\":[{\"type\":\"text\",\"text\":\"...\"}]}]}}]}\n\
\n\
data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\
\n\
data: [DONE]\n\n";

        let (tx, mut rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse.as_bytes()), &tx, false)
            .await
            .unwrap();

        assert!(
            matches!(&resp.message.content[0], ContentBlock::Thinking { thinking, .. } if thinking == "Let me think..."),
            "{:?}",
            resp.message.content[0],
        );
        assert!(matches!(&resp.message.content[1], ContentBlock::Text { text } if text == "Hello"));

        let mut thinking_deltas = Vec::new();
        let mut text_deltas = Vec::new();
        while let Ok(e) = rx.try_recv() {
            match e {
                ProviderEvent::ThinkingDelta { text } => thinking_deltas.push(text),
                ProviderEvent::TextDelta { text } => text_deltas.push(text),
                _ => {}
            }
        }

        assert_eq!(text_deltas, vec!["Hello"]);
        assert_eq!(thinking_deltas, vec!["Let me think", "..."]);
    }

    static TEST_CONFIG: OpenAiCompatConfig = OpenAiCompatConfig {
        slug: Cow::Borrowed("top-p-test"),
        api_key_env: Cow::Borrowed(""),
        base_url: Cow::Borrowed("https://example.test/v1"),
        max_tokens_field: Cow::Borrowed(DEFAULT_MAX_TOKENS_FIELD),
        include_stream_usage: true,
        usage_cost: false,
        provider_name: Cow::Borrowed("test"),
    };

    fn test_model(family: ModelFamily) -> Model {
        Model {
            id: "test-model".into(),
            provider: Arc::<str>::from("test"),
            tier: ModelTier::Medium,
            family,
            supports_tool_examples_override: None,
            thinking_override: None,
            supports_vision_override: None,
            supports_fast_override: None,
            pricing: ModelPricing::default(),
            subsidised_by: None,
            discovered_free: false,
            max_output_tokens: Some(8192),
            turn_output_tokens: None,
            sources: FactSources::default(),
            context_window: 131_072,
            thinking_fields: None,
        }
    }

    fn test_provider() -> OpenAiCompatProvider {
        OpenAiCompatProvider {
            client: super::super::http_client(super::super::Timeouts::default()),
            config: Cow::Borrowed(&TEST_CONFIG),
            stream_timeout: TEST_STREAM_TIMEOUT,
            resolved_base_url: None,
        }
    }

    #[test_case(FIREWORKS_BASE, None, None ; "default_without_slash")]
    #[test_case(FIREWORKS_BASE_WITH_SLASH, None, None ; "default_with_slash")]
    #[test_case(UNUSED_BASE, Some(FIREWORKS_BASE), None ; "configured_without_slash")]
    #[test_case(UNUSED_BASE, Some(FIREWORKS_BASE_WITH_SLASH), None ; "configured_with_slash")]
    #[test_case(UNUSED_BASE, Some(UNUSED_BASE), Some(FIREWORKS_BASE) ; "auth_without_slash")]
    #[test_case(UNUSED_BASE, Some(UNUSED_BASE), Some(FIREWORKS_BASE_WITH_SLASH) ; "auth_with_slash")]
    fn build_request_normalizes_base_url(
        default: &str,
        configured: Option<&str>,
        auth: Option<&str>,
    ) {
        let mut provider = test_provider();
        provider.config.to_mut().base_url = default.to_owned().into();
        provider.resolved_base_url = configured.map(str::to_owned);
        let auth = ResolvedAuth::for_test(auth.map(str::to_owned), Vec::new());

        let request = provider
            .build_request(Method::POST, "/chat/completions", &auth)
            .build()
            .unwrap();

        assert_eq!(request.url().as_str(), FIREWORKS_CHAT_URL);
    }

    #[tokio::test]
    async fn list_models_normalizes_base_url() {
        let (base_url, requests) = serve(MODELS_SCRIPT);
        let auth = ResolvedAuth::for_test(Some(format!("{base_url}/")), Vec::new());

        let models = test_provider().do_list_models(&auth).await.unwrap();

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, MODEL_ID);
        let requests = requests.lock().unwrap();
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, MODELS_URL_PATH);
    }

    #[tokio::test]
    async fn requests_keep_the_recorded_header_set() {
        let (base_url, requests) = serve(MODELS_SCRIPT);
        let auth = ResolvedAuth::for_test(Some(base_url), Vec::new());

        test_provider().do_list_models(&auth).await.unwrap();

        let requests = requests.lock().unwrap();
        let headers = &requests[0].headers;
        assert_eq!(headers[ACCEPT_HEADER], ANY_MEDIA_TYPE);
        let encodings = &headers[ACCEPT_ENCODING_HEADER];
        assert!(
            encodings.contains(GZIP),
            "{ENCODINGS_ARE_RECORDED}: {encodings}"
        );
        assert!(
            encodings.contains(DEFLATE),
            "{ENCODINGS_ARE_RECORDED}: {encodings}"
        );
        assert_eq!(headers[USER_AGENT_HEADER], super::super::user_agent());
    }

    /// maki's own user agent, then the declaration's, then the credentials':
    /// each replaces the one below it, and only one ever goes out.
    #[test_case(None, DECLARED_AGENT ; "declared_over_makis")]
    #[test_case(Some(CREDENTIAL_AGENT), CREDENTIAL_AGENT ; "credentials_over_declared")]
    #[tokio::test]
    async fn each_header_layer_replaces_the_one_below(credential: Option<&str>, expected: &str) {
        let (base_url, requests) = serve(REJECTED_SCRIPT);
        let credentials = credential
            .map(|agent| (USER_AGENT_HEADER.to_owned(), agent.to_owned()))
            .into_iter()
            .collect();
        let auth = ResolvedAuth::for_test(Some(base_url), credentials);
        let declared = parse_headers([(USER_AGENT_HEADER, DECLARED_AGENT)]).unwrap();
        let (tx, _rx) = unbounded_channel();

        let _ = test_provider()
            .do_stream(
                &test_model(ModelFamily::Generic),
                &declared,
                &json!({}),
                &tx,
                &auth,
            )
            .await;

        let requests = requests.lock().unwrap();
        assert_eq!(requests[0].headers.values(USER_AGENT_HEADER), [expected]);
    }

    #[test_case("test-model", ModelFamily::Gpt, ThinkingConfig::Off, true ; "gpt_off_sends")]
    #[test_case("test-model", ModelFamily::Gpt, ThinkingConfig::Adaptive, false ; "gpt_thinking_omits")]
    #[test_case("test-model", ModelFamily::Generic, ThinkingConfig::Adaptive, true ; "generic_thinking_sends")]
    #[test_case("test-model", ModelFamily::Glm, ThinkingConfig::Effort(crate::Effort::High), true ; "glm_effort_sends")]
    #[test_case("anthropic/claude-opus-4-7", ModelFamily::Generic, ThinkingConfig::Off, false ; "gateway_adaptive_only_claude_omits")]
    fn build_body_top_p_gated(
        model_id: &str,
        family: ModelFamily,
        thinking: ThinkingConfig,
        sent: bool,
    ) {
        let model = Model {
            id: model_id.into(),
            ..test_model(family)
        };
        let body = test_provider().build_body(
            &model,
            &[Message::user("hi".into())],
            "",
            &json!([]),
            thinking,
            Some(0.8),
        );
        assert_eq!(body.get("top_p") == Some(&json!(0.8)), sent);
    }

    /// Keys are sorted, see `request_body_wire_format` in `anthropic/shared.rs`.
    #[test]
    fn request_body_wire_format() {
        let body = test_provider().build_body(
            &test_model(ModelFamily::Generic),
            &tool_load_turn(),
            SYSTEM,
            &tools(),
            ThinkingConfig::Off,
            None,
        );
        insta::with_settings!({sort_maps => true}, {
            insta::assert_json_snapshot!(body);
        });
    }

    #[test]
    fn build_body_omits_top_p_when_unset() {
        let body = test_provider().build_body(
            &test_model(ModelFamily::Generic),
            &[Message::user("hi".into())],
            "",
            &json!([]),
            ThinkingConfig::Off,
            None,
        );
        assert!(body.get("top_p").is_none());
    }
}
