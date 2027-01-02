use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use maki_storage::blocking;
use maki_storage::id::SessionRef;
use reqwest::header::HeaderMap;
use reqwest::{Client, Request};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};

use super::anthropic::shared;
use super::openai::responses;
use super::openai_compat;
use crate::model::{Model, ModelFamily, ModelInfo, ModelPricing, ModelTier, lookup_entry};
use crate::model_registry;
use crate::provider::{BoxFuture, Provider};
use crate::providers::{ResolvedAuth, Timeouts};
use crate::spec::{AuthDoc, Build, CatalogDoc, GeneratedDocs, LoginConfig, Native, ProviderSpec};
use crate::{
    AgentError, Effort, EffortDialect, Message, ProviderEvent, RequestOptions, StreamResponse,
    ThinkingConfig, dialect,
};
use maki_config::ThinkingDisplay;
use maki_config::providers::Protocol;

pub mod auth;

pub(crate) const SLUG: &str = "copilot";
const DISPLAY_NAME: &str = "Copilot";
const ENV_VAR: &str = "GH_COPILOT_TOKEN";
const DEFAULT_API_ENDPOINT: &str = "https://api.githubcopilot.com";
const LOGIN_URL: &str = "https://github.com/settings/copilot";
/// Prose, not a value: the real endpoint is discovered over GraphQL.
const DOC_API_URL: &str =
    "https://api.githubcopilot.com (or GraphQL-discovered Copilot API endpoint)";
const FEATURES: &str = "Native Copilot Chat HTTP API with model endpoint discovery";
const AUTH_NOTE: &str = "(or run `maki auth login copilot` to import a token from gh CLI, the Copilot client, or the system keyring)";

/// No Aperture route: Copilot's auth is GraphQL-discovered, not a clean proxy
/// target.
pub(crate) const SPEC: ProviderSpec = ProviderSpec {
    slug: SLUG,
    display_name: DISPLAY_NAME,
    api_key_env: ENV_VAR,
    family: ModelFamily::Generic,
    supports_thinking: false,
    supports_deferred_tools: false,
    supports_fast: false,
    fast_exclude_prefixes: &[],
    sends_thinking,
    thinking_fields_fallback: |_| None,
    accepts_arbitrary_models: true,
    catalog_is_authoritative: true,
    fallback_max_output: Some(100_000),
    fallback_context_window: 200_000,
    models_toml: include_str!("../../../models/copilot.toml"),
    pricing_schedule: None,
    build: Build::Native(Native {
        new: create,
        with_auth: create_with_auth,
    }),
    aperture: None,
    login: Some(LoginConfig {
        protocol: Protocol::Openai,
        default_base_url: DEFAULT_API_ENDPOINT,
        default_model: None,
        plans: None,
        login_url: Some(LOGIN_URL),
        needs_url: false,
    }),
    docs: GeneratedDocs {
        api_urls: &[DOC_API_URL],
        features: Some(FEATURES),
        auth: AuthDoc::EnvVarWith(AUTH_NOTE),
        catalog: CatalogDoc::Table,
        trailing_notes: &[],
    },
};

fn create(timeouts: Timeouts) -> Result<Box<dyn Provider>, AgentError> {
    Ok(Box::new(Copilot::new(timeouts)?))
}

fn create_with_auth(
    auth: Arc<Mutex<ResolvedAuth>>,
    timeouts: Timeouts,
    system_prefix: Option<String>,
) -> Box<dyn Provider> {
    Box::new(Copilot::with_auth(auth, timeouts).with_system_prefix(system_prefix))
}

inventory::submit!(SPEC.config_row());
const GRAPHQL_QUERY: &str = "query { viewer { copilotEndpoints { api } } }";
/// Also pins the `/models` shape: `2025-10-01` leaves out `billing.token_prices`,
/// and by `2026-07-01` its `cache_price` is called `cache_read_price`.
const API_VERSION_HEADER: &str = "2026-08-01";
const EDITOR_VERSION_HEADER: &str = concat!("Maki/", env!("CARGO_PKG_VERSION"));
/// Without it the gateway falls back to the `copilot-language-server`
/// integrator, which intermittently rejects newer models such as gpt-6-luna.
const INTEGRATION_ID_HEADER: &str = "vscode-chat";
const CHAT_COMPLETIONS_PATH: &str = "/chat/completions";
const RESPONSES_PATH: &str = "/responses";
const MESSAGES_PATH: &str = "/v1/messages";
const MODELS_PATH: &str = "/models";
const CONVERSATION_AGENT: &str = "conversation-agent";

/// Scales `/models` AI-credit prices (1 credit = $0.01) to USD per 1M tokens.
const AIC_TO_USD_PER_MILLION: f64 = 10_000.0;
/// `copilot_usage.total_nano_aiu` is billed in nano AI credits.
const NANO_AIU_PER_USD: f64 = 100_000_000_000.0;

pub struct Copilot {
    client: Client,
    stream_timeout: Duration,
    credentials: Credentials,
    system_prefix: Option<String>,
    models: Mutex<HashMap<String, CopilotModel>>,
}

enum Credentials {
    /// Discovered on the first request after construction or `reload_auth`,
    /// which every agent respawn runs. The lock is held across the discovery,
    /// so concurrent first requests share one.
    Discovered(AsyncMutex<Option<Arc<CopilotSession>>>),
    /// Read per request, since the plugin or Aperture route that owns the
    /// cell can swap the token in it between calls.
    Routed(Arc<Mutex<ResolvedAuth>>),
}

impl Copilot {
    pub fn new(timeouts: super::Timeouts) -> Result<Self, AgentError> {
        auth::load_token()?;
        Ok(Self {
            client: super::http_client(timeouts),
            stream_timeout: timeouts.stream,
            credentials: Credentials::Discovered(AsyncMutex::default()),
            system_prefix: None,
            models: Mutex::default(),
        })
    }

    pub(crate) fn with_auth(
        auth: Arc<Mutex<super::ResolvedAuth>>,
        timeouts: super::Timeouts,
    ) -> Self {
        Self {
            client: super::http_client(timeouts),
            stream_timeout: timeouts.stream,
            credentials: Credentials::Routed(auth),
            system_prefix: None,
            models: Mutex::default(),
        }
    }

    pub(crate) fn with_system_prefix(mut self, prefix: Option<String>) -> Self {
        self.system_prefix = prefix;
        self
    }

    async fn auth(&self) -> Result<Arc<CopilotSession>, AgentError> {
        let cell = match &self.credentials {
            Credentials::Routed(auth) => {
                let CopilotAuth { token, endpoint } =
                    copilot_auth_from_resolved(&auth.lock().unwrap())?;
                let auth = blocking(move || RequestAuth::load(&token)).await?;
                return Ok(Arc::new(auth.at(endpoint)));
            }
            Credentials::Discovered(cell) => cell,
        };
        let mut cell = cell.lock().await;
        if let Some(auth) = cell.as_ref() {
            return Ok(Arc::clone(auth));
        }

        let (creds, auth) = blocking(|| {
            let creds = auth::load_token()?;
            let auth = RequestAuth::load(&creds.api_key)?;
            Ok::<_, AgentError>((creds, auth))
        })
        .await?;
        let host = creds.host.as_deref().unwrap_or("github.com");
        let endpoint =
            discover_api_endpoint(&self.client, &creds.api_key, &auth::graphql_url(host)).await;
        Ok(Arc::clone(cell.insert(Arc::new(auth.at(endpoint)))))
    }

    async fn model_endpoint(&self, model_id: &str) -> Result<Endpoint, AgentError> {
        if let Some(model) = self.models.lock().unwrap().get(model_id).cloned() {
            return Ok(model.endpoint());
        }

        let models = self.fetch_models().await?;
        self.remember(models);
        let known = self.models.lock().unwrap();
        known
            .get(model_id)
            .map(CopilotModel::endpoint)
            .ok_or_else(|| {
                let mut available = known.keys().map(String::as_str).collect::<Vec<_>>();
                available.sort_unstable();
                AgentError::Config {
                    message: format!(
                        "'{model_id}' is not enabled for this Copilot account. Available: {}",
                        available.join(", ")
                    ),
                }
            })
    }

    /// Merges instead of replacing. `/models` sometimes leaves out a model
    /// it listed a moment ago, and forgetting it would make that model fail
    /// mid-session.
    fn remember(&self, models: Vec<CopilotModel>) {
        self.models
            .lock()
            .unwrap()
            .extend(models.into_iter().map(|model| (model.id.clone(), model)));
    }

    async fn fetch_models(&self) -> Result<Vec<CopilotModel>, AgentError> {
        let auth = self.auth().await?;
        let request = auth
            .listing
            .finish(self.client.get(format!("{}{MODELS_PATH}", auth.endpoint)))?;
        let body_text = success_text(&self.client, request).await?;

        let body: CopilotModelsResponse = serde_json::from_str(&body_text)?;
        let mut models = body
            .data
            .into_iter()
            .filter_map(
                |value| match serde_json::from_value::<CopilotModel>(value) {
                    Ok(model) => Some(model),
                    Err(err) => {
                        warn!(error = %err, "skipping malformed Copilot model metadata");
                        None
                    }
                },
            )
            .filter(CopilotModel::is_enabled_chat_model)
            .collect::<Vec<_>>();

        if let Some(default_pos) = models.iter().position(|model| model.is_chat_default) {
            let default_model = models.remove(default_pos);
            models.insert(0, default_model);
        }

        Ok(models)
    }

    async fn stream_chat_completions(
        &self,
        model: &Model,
        messages: &[Message],
        system: &str,
        tools: &Value,
        event_tx: &UnboundedSender<ProviderEvent>,
    ) -> Result<StreamResponse, AgentError> {
        let auth = self.auth().await?;
        let wire_tools = openai_compat::convert_tools(tools);
        let mut body = json!({
            "model": model.id,
            "messages": openai_compat::convert_messages(messages, system),
            "n": 1,
            "stream": true,
            "temperature": 0.1,
        });
        if wire_tools.as_array().is_some_and(|tools| !tools.is_empty()) {
            body["tools"] = wire_tools;
        }

        let request = self.build_post(&auth, CHAT_COMPLETIONS_PATH, &body, &[])?;
        super::ok_sse(&self.client, request, self.stream_timeout, |body| {
            openai_compat::parse_sse(body, event_tx, false)
        })
        .await
    }

    async fn stream_responses(
        &self,
        model: &Model,
        messages: &[Message],
        system: &str,
        tools: &Value,
        event_tx: &UnboundedSender<ProviderEvent>,
        thinking: ThinkingConfig,
    ) -> Result<StreamResponse, AgentError> {
        let auth = self.auth().await?;
        let mut body = responses::build_body(
            model,
            messages,
            system,
            tools,
            false,
            responses::SystemChannel::DeveloperMessage,
        );
        let reasoning_info = model_registry::provider_info::<CopilotModelInfo>(SLUG, &model.id)
            .or_else(|| {
                self.models
                    .lock()
                    .unwrap()
                    .get(&model.id)
                    .map(CopilotModel::reasoning_info)
                    .map(Arc::new)
            });
        if let Some(info) = reasoning_info {
            responses::apply_responses_reasoning(
                &mut body,
                thinking,
                model,
                &effort_dialect(&info),
            );
        }
        responses::do_stream(
            &self.client,
            model,
            &HeaderMap::new(),
            &body,
            event_tx,
            &auth.turn,
            self.stream_timeout,
            false,
        )
        .await
    }

    async fn stream_messages(
        &self,
        model: &Model,
        messages: &[Message],
        system: &str,
        tools: &Value,
        event_tx: &UnboundedSender<ProviderEvent>,
        thinking: ThinkingConfig,
    ) -> Result<StreamResponse, AgentError> {
        let auth = self.auth().await?;
        let body = messages_body(model, messages, system, tools, thinking);
        let request = self.build_post(
            &auth,
            MESSAGES_PATH,
            &body,
            &[("anthropic-version", super::anthropic::API_VERSION)],
        )?;
        super::ok_sse(&self.client, request, self.stream_timeout, |body| {
            super::anthropic::parse_sse(body, event_tx, ThinkingDisplay::Summarized)
        })
        .await
    }

    /// A conversation turn: the JSON body under maki's headers and
    /// `headers`, with the credentials and `[copilot.headers]` over them.
    fn build_post(
        &self,
        auth: &CopilotSession,
        path: &str,
        body: &Value,
        headers: &[(&str, &str)],
    ) -> Result<Request, AgentError> {
        let body = serde_json::to_vec(body)?;
        debug!(path, body_bytes = body.len(), "sending Copilot API request");
        let builder = headers.iter().fold(
            self.client
                .post(format!("{}{path}", auth.endpoint))
                .header("content-type", "application/json"),
            |builder, &(name, value)| builder.header(name, value),
        );
        auth.turn.finish(builder.body(body))
    }
}

/// Prices a turn from the `copilot_usage` bill Copilot attaches to every stream,
/// next to the usage counts: on the final chat completions chunk, on
/// `message_delta`, and on `response.completed`, always at the top level of the
/// event rather than inside `usage`. It already reflects the context tier the
/// request landed in, which raises every rate past a per-model prompt size, so
/// it beats any table we could keep. Read loosely so an unexpected shape only
/// leaves the turn unpriced instead of failing the whole event.
pub(crate) fn copilot_usd(copilot_usage: &Value) -> Option<f64> {
    copilot_usage["total_nano_aiu"]
        .as_f64()
        .map(|nano_aiu| nano_aiu / NANO_AIU_PER_USD)
}

struct CopilotAuth {
    token: String,
    endpoint: String,
}

/// The listing and the conversation-turn credentials, with `[copilot.headers]`
/// over them.
struct RequestAuth {
    listing: ResolvedAuth,
    turn: ResolvedAuth,
}

impl RequestAuth {
    /// Reads `providers.toml`, so it runs on the blocking pool, and before
    /// the endpoint discovery, so a broken `[copilot.headers]` fails without
    /// that round trip.
    fn load(token: &str) -> Result<Self, AgentError> {
        Ok(Self {
            listing: copilot_auth(token, None)?,
            turn: copilot_auth(token, Some(CONVERSATION_AGENT))?,
        })
    }

    fn at(self, endpoint: String) -> CopilotSession {
        CopilotSession {
            listing: self.listing,
            turn: self.turn.with_base_url(Some(endpoint.clone())),
            endpoint,
        }
    }
}

struct CopilotSession {
    endpoint: String,
    listing: ResolvedAuth,
    turn: ResolvedAuth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Endpoint {
    ChatCompletions,
    Responses,
    Messages,
}

#[derive(Clone, Deserialize)]
struct CopilotModel {
    id: String,
    #[serde(default)]
    policy: Option<CopilotModelPolicy>,
    #[serde(default)]
    capabilities: CopilotModelCapabilities,
    #[serde(default)]
    billing: CopilotModelBilling,
    #[serde(default)]
    is_chat_default: bool,
    #[serde(default)]
    model_picker_enabled: bool,
    #[serde(default)]
    model_picker_category: Option<CopilotModelCategory>,
    #[serde(default)]
    supported_endpoints: Vec<String>,
}

#[derive(Clone, Default, Deserialize)]
struct CopilotModelBilling {
    #[serde(default)]
    token_prices: Option<CopilotTokenPrices>,
}

#[derive(Clone, Default, Deserialize)]
struct CopilotTokenPrices {
    #[serde(default)]
    batch_size: u32,
    #[serde(default)]
    default: Option<CopilotTokenPriceTier>,
}

#[derive(Clone, Default, Deserialize)]
struct CopilotTokenPriceTier {
    #[serde(default)]
    input_price: f64,
    #[serde(default)]
    output_price: f64,
    #[serde(default)]
    cache_read_price: f64,
    cache_write_price: Option<f64>,
    max_prompt_tokens: Option<u32>,
}

impl CopilotModel {
    /// `model_picker_enabled` is left out on purpose. It only hides a model
    /// from Copilot's own picker, the account can still use it, so routing
    /// needs it here and only `list_models` filters on it.
    fn is_enabled_chat_model(&self) -> bool {
        self.capabilities.model_type == "chat"
            && self
                .policy
                .as_ref()
                .is_none_or(|policy| policy.state == "enabled")
    }

    fn model_info(&self) -> ModelInfo {
        let reasoning = self.reasoning_info();
        ModelInfo {
            id: self.id.clone(),
            context_window: self.context_window(),
            max_output_tokens: self.capabilities.limits.max_output_tokens,
            pricing: self.pricing(),
            supports_thinking: Some(self.supports_thinking()),
            supports_vision: Some(self.capabilities.supports.vision),
            tier: self
                .model_picker_category
                .and_then(CopilotModelCategory::tier),
            provider_info: Some(Arc::new(reasoning)),
            ..Default::default()
        }
    }

    /// The chat completions body carries no reasoning field, so declaring
    /// thinking there would offer the user a setting the request drops.
    fn supports_thinking(&self) -> bool {
        let supports = &self.capabilities.supports;
        self.endpoint() != Endpoint::ChatCompletions
            && (!supports.reasoning_effort.is_empty()
                || supports.adaptive_thinking
                || supports.max_thinking_budget.is_some()
                || supports.min_thinking_budget.is_some())
    }

    fn reasoning_info(&self) -> CopilotModelInfo {
        let mut reasoning_efforts = self
            .capabilities
            .supports
            .reasoning_effort
            .iter()
            .filter_map(|effort| effort.parse().ok())
            .collect::<Vec<_>>();
        reasoning_efforts.sort_unstable();
        reasoning_efforts.dedup();
        CopilotModelInfo {
            reasoning_off: self
                .capabilities
                .supports
                .reasoning_effort
                .iter()
                .any(|effort| effort == dialect::OFF),
            reasoning_efforts,
            adaptive_thinking: self.capabilities.supports.adaptive_thinking,
            endpoint: self.endpoint(),
        }
    }

    /// `max_context_window_tokens` spans the long-context tier where a model
    /// has one; the default tier's window is its prompt cap plus the output.
    fn context_window(&self) -> Option<u32> {
        let limits = &self.capabilities.limits;
        self.billing
            .token_prices
            .as_ref()
            .and_then(|prices| prices.default.as_ref())
            .and_then(|default| default.max_prompt_tokens)
            .zip(limits.max_output_tokens)
            .map(|(prompt, output)| prompt.saturating_add(output))
            .or(limits.max_context_window_tokens)
    }

    /// `/models` reports prices in AI credits per billing batch (1 credit =
    /// $0.01), scaled to USD per 1M tokens for [`ModelPricing`]. Only the
    /// default context tier is read. A model without a cache write price
    /// inherits it from the static spec by id prefix, so cost accounting
    /// matches the offline path.
    fn pricing(&self) -> Option<ModelPricing> {
        let token_prices = self.billing.token_prices.as_ref()?;
        let default = token_prices.default.as_ref()?;
        let batch_size = f64::from(token_prices.batch_size);
        if batch_size == 0.0 {
            return None;
        }
        let usd_per_million = AIC_TO_USD_PER_MILLION / batch_size;
        let cache_write = default.cache_write_price.map_or_else(
            || {
                lookup_entry(SPEC.models(), &self.id)
                    .and_then(|entry| entry.pricing.as_ref())
                    .map_or(0.0, |pricing| pricing.cache_write)
            },
            |price| price * usd_per_million,
        );
        Some(ModelPricing::per_million(
            default.input_price * usd_per_million,
            default.output_price * usd_per_million,
            cache_write,
            default.cache_read_price * usd_per_million,
        ))
    }

    fn endpoint(&self) -> Endpoint {
        if self
            .supported_endpoints
            .iter()
            .any(|endpoint| endpoint == MESSAGES_PATH)
        {
            Endpoint::Messages
        } else if self
            .supported_endpoints
            .iter()
            .any(|endpoint| endpoint == RESPONSES_PATH)
        {
            Endpoint::Responses
        } else {
            Endpoint::ChatCompletions
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CopilotModelCategory {
    Lightweight,
    Versatile,
    Powerful,
    #[serde(other)]
    Unknown,
}

impl CopilotModelCategory {
    const fn tier(self) -> Option<ModelTier> {
        match self {
            Self::Lightweight => Some(ModelTier::Weak),
            Self::Versatile => Some(ModelTier::Medium),
            Self::Powerful => Some(ModelTier::Strong),
            Self::Unknown => None,
        }
    }
}

#[derive(Clone, Default, Deserialize)]
struct CopilotModelPolicy {
    #[serde(default)]
    state: String,
}

#[derive(Clone, Default, Deserialize)]
struct CopilotModelCapabilities {
    #[serde(default, rename = "type")]
    model_type: String,
    #[serde(default)]
    limits: CopilotModelLimits,
    #[serde(default)]
    supports: CopilotModelSupports,
}

#[derive(Clone, Default, Deserialize)]
struct CopilotModelLimits {
    max_context_window_tokens: Option<u32>,
    max_output_tokens: Option<u32>,
}

#[derive(Clone, Default, Deserialize)]
struct CopilotModelSupports {
    #[serde(default)]
    reasoning_effort: Vec<String>,
    #[serde(default)]
    adaptive_thinking: bool,
    max_thinking_budget: Option<u32>,
    min_thinking_budget: Option<u32>,
    #[serde(default)]
    vision: bool,
}

#[derive(Debug)]
struct CopilotModelInfo {
    reasoning_efforts: Vec<Effort>,
    reasoning_off: bool,
    adaptive_thinking: bool,
    endpoint: Endpoint,
}

#[derive(Deserialize)]
struct CopilotModelsResponse {
    #[serde(default)]
    data: Vec<Value>,
}

#[derive(Deserialize)]
struct GraphQlResponse {
    data: Option<GraphQlData>,
}

#[derive(Deserialize)]
struct GraphQlData {
    viewer: GraphQlViewer,
}

#[derive(Deserialize)]
struct GraphQlViewer {
    #[serde(rename = "copilotEndpoints")]
    copilot_endpoints: GraphQlCopilotEndpoints,
}

#[derive(Deserialize)]
struct GraphQlCopilotEndpoints {
    api: String,
}

async fn discover_api_endpoint(client: &Client, token: &str, graphql_url: &str) -> String {
    match try_discover_api_endpoint(client, token, graphql_url).await {
        Ok(endpoint) => endpoint,
        Err(err) => {
            warn!(error = %err, fallback = DEFAULT_API_ENDPOINT, "Copilot endpoint discovery failed");
            DEFAULT_API_ENDPOINT.to_owned()
        }
    }
}

async fn success_text(client: &Client, request: Request) -> Result<String, AgentError> {
    super::send_request(client, request, |response| async move {
        if !response.status().is_success() {
            return Err(AgentError::from_response(response).await);
        }
        Ok(response.text().await?)
    })
    .await
}

async fn try_discover_api_endpoint(
    client: &Client,
    token: &str,
    graphql_url: &str,
) -> Result<String, AgentError> {
    let body = json!({ "query": GRAPHQL_QUERY });
    let request = client
        .post(graphql_url)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(serde_json::to_vec(&body)?)
        .build()?;
    let body_text = success_text(client, request).await?;

    let parsed: GraphQlResponse = serde_json::from_str(&body_text)?;
    parsed
        .data
        .map(|data| data.viewer.copilot_endpoints.api)
        .ok_or_else(|| AgentError::Config {
            message: "Copilot endpoint discovery response contained no data".into(),
        })
}

/// Every Copilot request's credentials and identity, with `[copilot.headers]`
/// over them.
fn copilot_auth(token: &str, interaction_type: Option<&str>) -> Result<ResolvedAuth, AgentError> {
    ResolvedAuth::new(SLUG, copilot_headers(token, interaction_type))
}

fn copilot_headers(token: &str, interaction_type: Option<&str>) -> Vec<(String, String)> {
    let mut headers = vec![
        ("authorization".into(), format!("Bearer {token}")),
        ("editor-version".into(), EDITOR_VERSION_HEADER.into()),
        (
            "copilot-integration-id".into(),
            INTEGRATION_ID_HEADER.into(),
        ),
        ("x-github-api-version".into(), API_VERSION_HEADER.into()),
    ];
    if let Some(interaction_type) = interaction_type {
        headers.extend([
            ("x-initiator".into(), "agent".into()),
            ("x-interaction-type".into(), interaction_type.into()),
            ("openai-intent".into(), interaction_type.into()),
        ]);
    }
    headers
}

fn copilot_auth_from_resolved(auth: &super::ResolvedAuth) -> Result<CopilotAuth, AgentError> {
    let token = auth
        .access_token()
        .map(str::to_owned)
        .ok_or_else(|| AgentError::Config {
            message: "dynamic Copilot provider missing Bearer authorization header".into(),
        })?;
    let endpoint = auth
        .base_url
        .clone()
        .unwrap_or_else(|| DEFAULT_API_ENDPOINT.into());
    Ok(CopilotAuth { token, endpoint })
}

fn messages_body(
    model: &Model,
    messages: &[Message],
    system: &str,
    tools: &Value,
    thinking: ThinkingConfig,
) -> Value {
    let system = [shared::SystemBlock {
        r#type: "text",
        text: system,
        cache_control: Some(shared::EPHEMERAL),
    }];
    let mut body = shared::build_request_body_with_system(
        model,
        messages,
        &system,
        tools,
        thinking,
        ThinkingDisplay::Summarized,
        None,
    );
    body["model"] = json!(model.id);
    body["stream"] = json!(true);
    body
}

fn effort_dialect(info: &CopilotModelInfo) -> EffortDialect<'_> {
    EffortDialect {
        name: None,
        supported: if info.reasoning_efforts.is_empty() {
            dialect::PREFER_HIGH.supported
        } else {
            &info.reasoning_efforts
        },
        adaptive: (!info.adaptive_thinking).then_some(Effort::High),
        off: info.reasoning_off.then_some(dialect::OFF),
    }
}

fn sends_thinking(model: &Model, choice: ThinkingConfig) -> ThinkingConfig {
    model_registry::provider_info::<CopilotModelInfo>(SLUG, &model.id)
        .map_or(choice, |info| listed_sends_thinking(&info, choice))
}

/// Only the responses endpoint renders thinking through the dialect. The
/// messages endpoint spells it natively and chat completions carries no
/// reasoning at all.
fn listed_sends_thinking(info: &CopilotModelInfo, choice: ThinkingConfig) -> ThinkingConfig {
    if info.endpoint == Endpoint::Responses {
        effort_dialect(info).sends(choice)
    } else {
        choice
    }
}

impl Provider for Copilot {
    fn stream_message<'a>(
        &'a self,
        model: &'a Model,
        messages: &'a [Message],
        system: &'a str,
        tools: &'a Value,
        event_tx: &'a UnboundedSender<ProviderEvent>,
        opts: RequestOptions,
        _session_id: Option<&'a SessionRef>,
    ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
        Box::pin(async move {
            let mut prefixed_system = String::new();
            let system = super::with_prefix(&self.system_prefix, system, &mut prefixed_system);
            let endpoint = self.model_endpoint(&model.id).await?;
            debug!(model = %model.id, ?endpoint, "running Copilot request");
            match endpoint {
                Endpoint::ChatCompletions => {
                    self.stream_chat_completions(model, messages, system, tools, event_tx)
                        .await
                }
                Endpoint::Responses => {
                    self.stream_responses(model, messages, system, tools, event_tx, opts.thinking)
                        .await
                }
                Endpoint::Messages => {
                    self.stream_messages(model, messages, system, tools, event_tx, opts.thinking)
                        .await
                }
            }
        })
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<crate::model::ModelInfo>, AgentError>> {
        Box::pin(async move {
            let models = self.fetch_models().await?;
            let infos = models
                .iter()
                .filter(|model| model.model_picker_enabled)
                .map(CopilotModel::model_info)
                .collect::<Vec<_>>();
            self.remember(models);
            Ok(infos)
        })
    }

    fn reload_auth(&self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async {
            if let Credentials::Discovered(cell) = &self.credentials {
                *cell.lock().await = None;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::env;

    use maki_config::ModelPolicy;
    use maki_config::providers::{ProviderDef, ProvidersConfig};
    use tempfile::TempDir;

    use super::*;
    use crate::provider::login_model;
    use crate::spec::ProviderRegistry;
    use crate::test_support::{Canned, Requests, isolated_home, serve};
    use crate::{ContentBlock, Role, TokenUsage};
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    const OPUS_CACHE_WRITE: f64 = 6.25;
    const HIDDEN_ONLY_CATALOG: &[Canned] = &[Canned::json(
        200,
        r#"{"data":[{"id":"gpt-4o-hidden","model_picker_enabled":false,"capabilities":{"type":"chat"},"supported_endpoints":["/responses"]}]}"#,
    )];
    const CLAUDE_SPEC: &str = "copilot/claude-opus-5";
    const REPLY: &str = "reply";
    const SOL: &str = "gpt-6.1-sol";
    const GPT_SPEC: &str = "copilot/gpt-5.4";
    const JSON_CONTENT_TYPE: &str = "application/json";
    const REJECTED: &[Canned] = &[Canned::json(400, r#"{"error":{"message":"rejected"}}"#)];
    const TUNNEL_REFUSED: Canned = Canned::json(502, r#"{"error":{"message":"no tunnel"}}"#);
    /// Two discoveries and three `/models` calls, each refused at its tunnel.
    const REFUSED_TUNNELS: &[Canned] = &[TUNNEL_REFUSED; 5];
    const CONNECT: &str = "CONNECT";
    const GRAPHQL_TUNNEL: &str = "api.github.com:443";
    const HTTPS_PROXY: &str = "https_proxy";
    const NO_PROXY_VARS: [&str; 2] = ["no_proxy", "NO_PROXY"];
    const TOKEN: &str = "ghu-test-discovery";
    const GATEWAY_HEADER: &str = "x-gateway-key";
    const UNSET_VAR_VALUE: &str = "${MAKI_TEST_COPILOT_UNSET}";

    #[test]
    fn endpoint_prefers_messages_then_responses_then_chat() {
        let mut model = CopilotModel {
            id: "claude-sonnet-4.5".into(),
            policy: None,
            capabilities: CopilotModelCapabilities {
                model_type: "chat".into(),
                ..Default::default()
            },
            billing: CopilotModelBilling::default(),
            is_chat_default: false,
            model_picker_enabled: true,
            model_picker_category: None,
            supported_endpoints: vec![CHAT_COMPLETIONS_PATH.into(), MESSAGES_PATH.into()],
        };
        assert_eq!(model.endpoint(), Endpoint::Messages);

        model.supported_endpoints = vec![RESPONSES_PATH.into()];
        assert_eq!(model.endpoint(), Endpoint::Responses);

        model.supported_endpoints.clear();
        assert_eq!(model.endpoint(), Endpoint::ChatCompletions);
    }

    #[test_case("gpt-4o-hidden", Some(Endpoint::Responses) ; "hidden_model_takes_its_listed_endpoint")]
    #[test_case("gpt-4o", None ; "unlisted_model_is_refused")]
    #[tokio::test]
    async fn endpoint_comes_from_the_whole_catalog(model_id: &str, expected: Option<Endpoint>) {
        let (base_url, _) = serve(HIDDEN_ONLY_CATALOG);
        let auth = ResolvedAuth::for_test(
            Some(base_url),
            vec![("Authorization".into(), "Bearer token".into())],
        );
        let copilot = Copilot::with_auth(Arc::new(Mutex::new(auth)), Timeouts::default());
        let result = copilot.model_endpoint(model_id).await;
        match expected {
            Some(endpoint) => assert_eq!(result.unwrap(), endpoint),
            None => assert!(matches!(result, Err(AgentError::Config { .. }))),
        }
    }

    /// The mock is the HTTPS proxy, so each discovery shows up as a tunnel
    /// to the GraphQL host and nothing leaves the machine.
    fn tunneled_copilot() -> (TempDir, Copilot, Requests) {
        let home = isolated_home();
        let (proxy, requests) = serve(REFUSED_TUNNELS);
        // SAFETY: Nextest runs each test in its own process, and the mock's
        // thread never reads the environment.
        unsafe {
            env::set_var(ENV_VAR, TOKEN);
            env::set_var(HTTPS_PROXY, &proxy);
            NO_PROXY_VARS.iter().for_each(|var| env::remove_var(var));
        }
        (home, Copilot::new(Timeouts::default()).unwrap(), requests)
    }

    fn discoveries(requests: &Requests) -> usize {
        requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.method == CONNECT && request.path == GRAPHQL_TUNNEL)
            .count()
    }

    #[tokio::test]
    async fn discovers_once_until_reload_auth() {
        let (_home, copilot, requests) = tunneled_copilot();

        let _ = tokio::join!(copilot.fetch_models(), copilot.fetch_models());
        assert_eq!(discoveries(&requests), 1);

        copilot.reload_auth().await.unwrap();
        let _ = copilot.fetch_models().await;
        assert_eq!(discoveries(&requests), 2);
    }

    #[tokio::test]
    async fn login_asks_for_the_listing_and_falls_back_to_the_curated_default() {
        let (_home, _copilot, requests) = tunneled_copilot();
        let curated = ProviderRegistry::find_default_for_tier(SLUG, ModelTier::Medium).unwrap();

        let spec = login_model(SLUG, &ModelPolicy::default()).await.unwrap();

        assert_eq!(discoveries(&requests), 1);
        assert_eq!(spec, format!("{SLUG}/{}", curated.prefixes[0]));
    }

    #[tokio::test]
    async fn broken_config_headers_fail_before_discovery() {
        let (_home, copilot, requests) = tunneled_copilot();
        let mut config = ProvidersConfig::default();
        let def = ProviderDef {
            headers: BTreeMap::from([(GATEWAY_HEADER.into(), UNSET_VAR_VALUE.into())]),
            ..ProviderDef::default()
        };
        config.upsert(SLUG.into(), def);
        config.save().unwrap();

        let result = copilot.fetch_models().await;
        assert!(matches!(result, Err(AgentError::Config { .. })));
        assert_eq!(discoveries(&requests), 0);
    }

    #[tokio::test]
    async fn responses_request_sends_each_header_once() {
        let (base_url, requests) = serve(REJECTED);
        let resolved = ResolvedAuth::for_test(
            Some(base_url),
            copilot_headers(TOKEN, Some(CONVERSATION_AGENT)),
        );
        let model = Model::from_spec(GPT_SPEC).unwrap();
        let (tx, _rx) = unbounded_channel();

        let _ = responses::do_stream(
            &Client::new(),
            &model,
            &HeaderMap::new(),
            &json!({}),
            &tx,
            &resolved,
            Duration::from_secs(1),
            false,
        )
        .await;

        let requests = requests.lock().unwrap();
        assert_eq!(
            requests[0].headers.values("content-type"),
            [JSON_CONTENT_TYPE]
        );
    }

    #[test]
    fn requests_identify_integrator() {
        assert!(copilot_headers(TOKEN, None).contains(&(
            "copilot-integration-id".into(),
            INTEGRATION_ID_HEADER.into()
        )));
    }

    #[test]
    fn parses_discovered_capabilities_and_category() {
        let model: CopilotModel = serde_json::from_value(json!({
            "id": "gpt-5.6-sol",
            "model_picker_enabled": true,
            "model_picker_category": "powerful",
            "supported_endpoints": ["/responses"],
            "capabilities": {
                "type": "chat",
                "limits": {
                    "max_context_window_tokens": 1_050_000,
                    "max_output_tokens": 128_000
                },
                "supports": {
                    "reasoning_effort": ["none", "low", "medium", "high"],
                    "adaptive_thinking": true,
                    "max_thinking_budget": 64_000,
                    "min_thinking_budget": 1_024,
                    "vision": true
                }
            }
        }))
        .unwrap();

        let info = model.model_info();
        assert_eq!(info.context_window, Some(1_050_000));
        assert_eq!(info.max_output_tokens, Some(128_000));
        assert_eq!(info.supports_thinking, Some(true));
        assert_eq!(info.supports_vision, Some(true));
        assert_eq!(info.tier, Some(ModelTier::Strong));
        let provider_info = info
            .provider_info
            .unwrap()
            .downcast::<CopilotModelInfo>()
            .unwrap();
        assert_eq!(
            provider_info.reasoning_efforts,
            vec![Effort::Low, Effort::Medium, Effort::High]
        );
        assert!(provider_info.reasoning_off);
        assert!(provider_info.adaptive_thinking);
    }

    #[test]
    fn unknown_category_keeps_model_without_tier() {
        let model: CopilotModel = serde_json::from_value(json!({
            "id": "gpt-6",
            "model_picker_enabled": true,
            "model_picker_category": "reasoning",
            "capabilities": { "type": "chat" }
        }))
        .unwrap();

        assert!(model.is_enabled_chat_model());
        assert_eq!(model.model_info().tier, None);
    }

    /// On the responses endpoint `adaptive` is the dialect's level, snapped to
    /// what the model lists. The Claude models report `adaptive_thinking` and
    /// take the messages endpoint, which spells the mode natively.
    #[test_case(RESPONSES_PATH, json!({"reasoning_effort": ["low", "high", "max"]}), Some(Effort::High); "responses sends a fixed level")]
    #[test_case(RESPONSES_PATH, json!({"reasoning_effort": ["low", "medium"]}), Some(Effort::Medium); "the level snaps to what the model lists")]
    #[test_case(RESPONSES_PATH, json!({"reasoning_effort": ["low", "high"], "adaptive_thinking": true}), None; "reported adaptive stays")]
    #[test_case(MESSAGES_PATH, json!({"max_thinking_budget": 32_000}), None; "messages spells it natively")]
    fn adaptive_effort_follows_the_endpoint_and_the_listing(
        endpoint: &str,
        supports: Value,
        expected: Option<Effort>,
    ) {
        let listed: CopilotModel = serde_json::from_value(json!({
            "id": SOL,
            "supported_endpoints": [endpoint],
            "capabilities": {"type": "chat", "supports": supports}
        }))
        .unwrap();
        assert_eq!(
            listed_sends_thinking(&listed.reasoning_info(), ThinkingConfig::Adaptive).level(),
            expected
        );
    }

    #[test_case(RESPONSES_PATH, true; "responses honors reasoning")]
    #[test_case(MESSAGES_PATH, true; "messages honors thinking")]
    #[test_case(CHAT_COMPLETIONS_PATH, false; "chat completions drops reasoning")]
    fn thinking_support_follows_endpoint(endpoint: &str, expected: bool) {
        let model: CopilotModel = serde_json::from_value(json!({
            "id": "reasoner",
            "supported_endpoints": [endpoint],
            "capabilities": {
                "type": "chat",
                "supports": {"reasoning_effort": ["low", "high"], "adaptive_thinking": true}
            }
        }))
        .unwrap();

        assert_eq!(model.model_info().supports_thinking, Some(expected));
    }

    #[test_case(ModelTier::Weak, "gpt-5.6-luna"; "weak defaults to luna")]
    #[test_case(ModelTier::Medium, "gpt-6.1-terra"; "medium defaults to terra")]
    #[test_case(ModelTier::Strong, "claude-opus-5.6"; "strong defaults to opus")]
    fn manifest_tier_default(tier: ModelTier, expected_prefix: &str) {
        assert_eq!(
            ProviderRegistry::find_default_for_tier("copilot", tier)
                .unwrap()
                .prefixes[0],
            expected_prefix
        );
    }

    #[test_case("copilot/gpt-5.6-luna", 1_000_000, 1_000_000, 0.20 + 1.20; "luna default rates")]
    #[test_case("copilot/claude-opus-5.5", 100_000, 100_000, 0.40 + 2.00; "opus 5.5 beats opus 5 prefix")]
    #[test_case("copilot/claude-opus-4.8-fast", 100_000, 100_000, 1.00 + 5.00; "opus 4.8 fast beats opus prefix")]
    fn manifest_models_report_cost(spec: &str, input: u64, output: u64, expected: f64) {
        let usage = TokenUsage {
            input,
            output,
            cache_creation: 0,
            cache_read: 0,
            cost: None,
        };
        let cost = Model::from_spec(spec)
            .unwrap()
            .list_cost(&usage, false)
            .unwrap();
        assert!((cost - expected).abs() < 1e-9);
    }

    #[test]
    fn token_prices_convert_aic_per_batch_to_usd_per_million() {
        let model: CopilotModel = serde_json::from_value(json!({
            "id": "claude-opus-5",
            "billing": {
                "token_prices": {
                    "batch_size": 500_000,
                    "default": {"input_price": 500.0, "output_price": 3000.0, "cache_read_price": 50.0, "cache_write_price": 62.5}
                }
            }
        }))
        .unwrap();

        let pricing = model.pricing().unwrap();
        assert_eq!(pricing.input, 10.0);
        assert_eq!(pricing.output, 60.0);
        assert_eq!(pricing.cache_read, 1.0);
        assert_eq!(pricing.cache_write, 1.25);
        assert!(pricing.fast.is_none());
    }

    #[test_case(json!({"max_context_window_tokens": 1_000_000, "max_output_tokens": 128_000}), json!({"batch_size": 1_000_000, "default": {"max_prompt_tokens": 200_000}}) => Some(328_000) ; "default_tier")]
    #[test_case(json!({"max_context_window_tokens": 200_000, "max_output_tokens": 64_000}), Value::Null => Some(200_000) ; "no_tiers")]
    fn context_window_is_the_default_tier(limits: Value, token_prices: Value) -> Option<u32> {
        let model: CopilotModel = serde_json::from_value(json!({
            "id": "claude-opus-5.5",
            "capabilities": {"type": "chat", "limits": limits},
            "billing": {"token_prices": token_prices}
        }))
        .unwrap();
        model.model_info().context_window
    }

    #[test]
    fn pricing_inherits_cache_write_from_manifest_by_prefix() {
        let billing = |id: &str| {
            json!({
                "id": id,
                "billing": {
                    "token_prices": {
                        "batch_size": 500_000,
                        "default": {"input_price": 250.0, "output_price": 1250.0, "cache_read_price": 25.0}
                    }
                }
            })
        };

        let opus: CopilotModel = serde_json::from_value(billing("claude-opus-5")).unwrap();
        let pricing = opus.pricing().unwrap();
        assert_eq!(pricing.input, 5.0);
        assert_eq!(pricing.output, 25.0);
        assert_eq!(pricing.cache_read, 0.5);
        assert_eq!(pricing.cache_write, OPUS_CACHE_WRITE);

        let unmatched: CopilotModel = serde_json::from_value(billing("gpt-5")).unwrap();
        assert_eq!(unmatched.pricing().unwrap().cache_write, 0.0);
    }

    #[test_case(json!(7_576_685_000_u64), 0.07576685 ; "long_context_luna_turn")]
    #[test_case(json!(0), 0.0 ; "free_turn")]
    #[test_case(json!(375_000.5), 0.000003750005 ; "float_total")]
    fn copilot_usd_converts_nano_credits_to_usd(nano_aiu: Value, expected_usd: f64) {
        let usd = copilot_usd(&json!({"total_nano_aiu": nano_aiu})).unwrap();
        assert!((usd - expected_usd).abs() < 1e-12);
    }

    #[test_case(Value::Null ; "no_billing_block")]
    #[test_case(json!({"token_details": []}) ; "no_total")]
    #[test_case(json!({"total_nano_aiu": "375000"}) ; "string_total")]
    #[test_case(json!("billed") ; "not_an_object")]
    fn copilot_usd_unusable_leaves_the_turn_unpriced(copilot_usage: Value) {
        assert!(copilot_usd(&copilot_usage).is_none());
    }

    #[test_case(json!({"id": "gpt-5"}) ; "no billing")]
    #[test_case(json!({"id": "gpt-5", "billing": {"token_prices": {"batch_size": 0, "default": {"input_price": 1.0, "output_price": 1.0, "cache_read_price": 0.1}}}}) ; "zero batch size")]
    fn pricing_falls_back_when_billing_unusable(billing: Value) {
        let model: CopilotModel = serde_json::from_value(billing).unwrap();
        assert!(model.pricing().is_none());
        assert!(model.model_info().pricing.is_none());
    }

    #[test]
    fn responses_reasoning_uses_effort_object_and_explicit_none() {
        let model = Model::from_spec("copilot/gpt-5.4").unwrap();
        let info = CopilotModelInfo {
            reasoning_efforts: vec![Effort::Low, Effort::Medium, Effort::High],
            reasoning_off: true,
            adaptive_thinking: false,
            endpoint: Endpoint::Responses,
        };
        let dialect = effort_dialect(&info);

        let mut body = json!({});
        responses::apply_responses_reasoning(&mut body, ThinkingConfig::Off, &model, &dialect);
        assert_eq!(body, json!({"reasoning": {"effort": "none"}}));

        let mut body = json!({});
        responses::apply_responses_reasoning(
            &mut body,
            ThinkingConfig::Effort(Effort::Medium),
            &model,
            &dialect,
        );
        assert_eq!(
            body,
            json!({"reasoning": {"effort": "medium", "summary": "auto"}})
        );
        assert!(body.get("reasoning_effort").is_none());
    }

    #[test]
    fn messages_body_drops_unsigned_thinking_without_cache_control() {
        let model = Model::from_spec(CLAUDE_SPEC).unwrap();
        let messages = vec![Message {
            role: Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "gpt reasoning summary".into(),
                    signature: None,
                    reasoning_id: None,
                    progress_update: false,
                },
                ContentBlock::Text { text: REPLY.into() },
            ],
            ..Default::default()
        }];

        let body = messages_body(&model, &messages, "system", &json!([]), ThinkingConfig::Off);

        assert_eq!(
            body["messages"],
            json!([{"role": "assistant", "content": [{"type": "text", "text": REPLY, "cache_control": {"type": "ephemeral"}}]}])
        );
    }

    #[test]
    fn messages_body_marks_system_tools_and_recent_messages_for_cache() {
        let model = Model::from_spec(CLAUDE_SPEC).unwrap();
        let messages = vec![
            Message::user("first".into()),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: "reply".into(),
                }],
                ..Default::default()
            },
            Message::user("latest".into()),
        ];
        let tools =
            json!([{"name": "tool", "description": "test", "input_schema": {"type": "object"}}]);

        let body = messages_body(&model, &messages, "system", &tools, ThinkingConfig::Off);

        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            body["tools"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(
            body["messages"][0]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert_eq!(
            body["messages"][1]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert_eq!(
            body["messages"][2]["content"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
    }

    #[test]
    fn filters_enabled_chat_models() {
        let enabled = CopilotModel {
            id: "gpt-5.4".into(),
            policy: Some(CopilotModelPolicy {
                state: "enabled".into(),
            }),
            capabilities: CopilotModelCapabilities {
                model_type: "chat".into(),
                ..Default::default()
            },
            billing: CopilotModelBilling::default(),
            is_chat_default: false,
            model_picker_enabled: true,
            model_picker_category: None,
            supported_endpoints: vec![],
        };
        assert!(enabled.is_enabled_chat_model());

        let disabled = CopilotModel {
            policy: Some(CopilotModelPolicy {
                state: "pending".into(),
            }),
            ..enabled
        };
        assert!(!disabled.is_enabled_chat_model());
    }
}
