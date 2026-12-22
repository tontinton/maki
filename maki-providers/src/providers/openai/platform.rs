use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use maki_storage::auth::OAuthTokens;
use maki_storage::id::SessionRef;
use maki_storage::sessions::Effort;
use reqwest::header::HeaderMap;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::ThinkingConfig;
use crate::headers::HeaderError;
use crate::model::{FactSource, FastSupport, Model, ModelInfo};
use crate::model_registry;
use crate::provider::{BoxFuture, Provider};
use crate::types::{EffortDialect, ThinkingFallback};
use crate::{
    AgentError, Message, ProviderEvent, ProviderUsage, RequestOptions, StreamResponse, UsageLimit,
    dialect,
};

use super::auth;
use crate::providers::ResolvedAuth;
use crate::providers::codec::SessionCarrier;
use crate::providers::managed_auth::ManagedAuth;
use crate::providers::openai_compat::{OpenAiCompatConfig, OpenAiCompatProvider};

static CONFIG: OpenAiCompatConfig = OpenAiCompatConfig {
    slug: Cow::Borrowed(super::SLUG),
    base_url: Cow::Borrowed("https://api.openai.com/v1"),
    max_tokens_field: Cow::Borrowed("max_completion_tokens"),
    include_stream_usage: true,
    usage_cost: false,
    provider_name: Cow::Borrowed("OpenAI"),
};

const GPT_PREFIX: &str = "gpt-";
const CODEX_MARKER: &str = "-codex";
const CODEX_5_1_PREFIX: &str = "gpt-5.1-codex";
const CODEX_5_1_MAX_PREFIX: &str = "gpt-5.1-codex-max";
/// Spoken by every generation newer than the ones named in
/// [`responses_dialect`], so a release reaches the right wire unannounced.
const NEWEST_DIALECT: &EffortDialect<'static> = &dialect::GPT_6;
/// How the chat completions path spells thinking for a model that does not.
const CHAT_THINKING: ThinkingFallback = ThinkingFallback::Dialect(&dialect::STANDARD);
const CODEX_PLAN_CONTEXT_WINDOW: u32 = 272_000;
const GPT_5_6_PLAN_CONTEXT_WINDOW: u32 = 372_000;
const GPT_6_3_ASTRA: &str = "gpt-6.3-astra";
const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
/// OpenAI keeps a cached prefix for 5 to 10 minutes unread, so the shorter
/// end is the one a fork can count on.
const PROMPT_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
// The backend lists a model only to clients at or past its minimal Codex CLI
// version. That gate guards Codex CLI features Maki never uses, so Maki claims a
// version no release will reach instead of trailing each one by an update.
const CODEX_CLIENT_VERSION: &str = "999.0.0";
const PLAN_MODELS_PATH: &str = "/models?client_version=";
const LISTED_VISIBILITY: &str = "list";
const ACCOUNT_ID_HEADER: &str = "chatgpt-account-id";
const FAST_SERVICE_TIER: &str = "priority";
const PROMPT_CACHE_KEY_FIELD: &str = "prompt_cache_key";
const SESSION_AFFINITY_HEADERS: &[Cow<'static, str>] = &[
    Cow::Borrowed("session-id"),
    Cow::Borrowed("x-client-request-id"),
];
/// Without a stable key the backend spreads a session's requests over cache
/// shards, so an unchanged prefix still misses most of the time.
const SESSION_AFFINITY: SessionCarrier = SessionCarrier {
    headers: Cow::Borrowed(SESSION_AFFINITY_HEADERS),
    body_field: Some(Cow::Borrowed(PROMPT_CACHE_KEY_FIELD)),
};
const IMAGE_MODALITY: &str = "image";
const EMPTY_USAGE_ERROR: &str =
    "OpenAI usage response contained no plan or rate limits; the endpoint schema likely changed";
const EMPTY_MODELS_ERROR: &str =
    "Codex models response listed no visible models; the endpoint schema likely changed";
const MILLIS_PER_SECOND: u64 = 1_000;
const SECONDS_PER_HOUR: u64 = 60 * 60;
const SECONDS_PER_DAY: u64 = 24 * SECONDS_PER_HOUR;
const SECONDS_PER_WEEK: u64 = 7 * SECONDS_PER_DAY;
const RATE_LIMITED: u16 = 429;
const RESETS_IN_SECONDS_FIELD: &str = "resets_in_seconds";
const RESETS_AT_FIELD: &str = "resets_at";

/// `gpt-6.2-sol` is `(6, 2)` and `gpt-6-luna` is `(6, 0)`.
fn gpt_generation(model_id: &str) -> Option<(u32, u32)> {
    let version = model_id.strip_prefix(GPT_PREFIX)?.split('-').next()?;
    let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// How the Responses API takes effort for a model, judged from its id so the
/// models of a generation route alike, named or not. `None` keeps a model
/// older than GPT-5.2 on chat completions.
fn responses_dialect(model_id: &str) -> Option<&'static EffortDialect<'static>> {
    if model_id.contains(CODEX_MARKER) {
        let is_5_1 =
            model_id.starts_with(CODEX_5_1_PREFIX) && !model_id.starts_with(CODEX_5_1_MAX_PREFIX);
        return Some(if is_5_1 {
            &dialect::CODEX_5_1
        } else {
            &dialect::CODEX
        });
    }
    match gpt_generation(model_id)? {
        (6.., _) => Some(NEWEST_DIALECT),
        (5, 6..) => Some(&dialect::GPT_5_6),
        (5, 2..) => Some(&dialect::CODING_PLAN),
        _ => None,
    }
}

/// The plan window until the backend declares the model's own: the curated
/// rows carry the platform API's far larger one.
fn plan_context_window(model_id: &str) -> u32 {
    match gpt_generation(model_id) {
        Some((5, 6)) => GPT_5_6_PLAN_CONTEXT_WINDOW,
        _ => CODEX_PLAN_CONTEXT_WINDOW,
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PlanModelsResponse {
    models: Vec<PlanModel>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PlanModel {
    slug: String,
    visibility: String,
    context_window: Option<u32>,
    max_context_window: Option<u32>,
    default_reasoning_level: Option<String>,
    supported_reasoning_levels: Vec<PlanReasoningLevel>,
    input_modalities: Vec<String>,
    service_tiers: Vec<PlanServiceTier>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PlanServiceTier {
    id: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PlanReasoningLevel {
    effort: String,
}

/// Effort levels the Codex backend declared for a plan model.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PlanModelInfo {
    efforts: Vec<Effort>,
    adaptive: Option<Effort>,
    off: bool,
    supports_fast: bool,
    account_id: Option<String>,
}

impl PlanModelInfo {
    fn dialect(&self) -> EffortDialect<'_> {
        EffortDialect {
            name: None,
            supported: &self.efforts,
            adaptive: self.adaptive,
            off: self.off.then_some(dialect::OFF),
        }
    }
}

impl PlanModel {
    /// The account id rides along so a later lookup can tell whether the
    /// listing still belongs to whoever is logged in now.
    fn into_info(self, account_id: Option<&str>) -> ModelInfo {
        let levels = &self.supported_reasoning_levels;
        let mut efforts: Vec<Effort> = levels
            .iter()
            .filter_map(|level| level.effort.parse().ok())
            .collect();
        efforts.sort_unstable();
        efforts.dedup();
        let info = PlanModelInfo {
            account_id: account_id.map(str::to_owned),
            supports_fast: self
                .service_tiers
                .iter()
                .any(|tier| tier.id == FAST_SERVICE_TIER),
            off: levels.iter().any(|level| level.effort == dialect::OFF),
            adaptive: self
                .default_reasoning_level
                .and_then(|level| level.parse().ok()),
            efforts,
        };
        let context_window = self
            .max_context_window
            .filter(|&max| self.slug == GPT_6_3_ASTRA && max > 0)
            .or(self.context_window)
            .filter(|&window| window > 0);
        ModelInfo {
            id: self.slug,
            context_window,
            supports_thinking: Some(!info.efforts.is_empty()),
            supports_vision: (!self.input_modalities.is_empty())
                .then(|| self.input_modalities.iter().any(|m| m == IMAGE_MODALITY)),
            provider_info: Some(Arc::new(info)),
            ..Default::default()
        }
    }
}

fn parse_plan_models(
    response: &str,
    account_id: Option<&str>,
) -> Result<Vec<ModelInfo>, AgentError> {
    let parsed: PlanModelsResponse = serde_json::from_str(response)?;
    let models: Vec<ModelInfo> = parsed
        .models
        .into_iter()
        .filter(|model| model.visibility == LISTED_VISIBILITY)
        .map(|model| model.into_info(account_id))
        .collect();
    if models.is_empty() {
        return Err(AgentError::Config {
            message: EMPTY_MODELS_ERROR.into(),
        });
    }
    Ok(models)
}

fn plan_account_id(auth: &ResolvedAuth) -> Option<&str> {
    auth.header(ACCOUNT_ID_HEADER)
        .filter(|value| !value.is_empty())
}

fn is_coding_plan(auth: &ResolvedAuth) -> bool {
    auth.base_url.as_deref() == Some(auth::CODING_PLAN_BASE_URL)
}

/// Fast is a subscription perk, so it takes a coding-plan login *and* a listing
/// that was fetched for that same account: switch accounts and yesterday's
/// answer is worthless. `Pending` is the honest answer while the listing is
/// still in flight, so the ui can hold on to a `/fast` typed at startup.
fn supports_plan_fast(
    auth: Option<&ResolvedAuth>,
    info: Option<&PlanModelInfo>,
    discovery_complete: bool,
) -> FastSupport {
    let account_id = auth
        .filter(|auth| is_coding_plan(auth))
        .and_then(plan_account_id);
    let Some(account_id) = account_id else {
        return FastSupport::Unsupported;
    };
    match info {
        Some(info) if info.account_id.as_deref() == Some(account_id) => {
            if info.supports_fast {
                FastSupport::Supported
            } else {
                FastSupport::Unsupported
            }
        }
        None if !discovery_complete => FastSupport::Pending,
        _ => FastSupport::Unsupported,
    }
}

/// Re-checked against the live auth rather than trusting `Model`, whose
/// override was stamped when the model was built and may predate a re-login.
fn apply_plan_fast(
    body: &mut Value,
    fast: bool,
    auth: &ResolvedAuth,
    info: Option<&PlanModelInfo>,
) {
    let complete = model_registry::discovery_complete(&CONFIG.slug);
    if fast && supports_plan_fast(Some(auth), info, complete) == FastSupport::Supported {
        body["service_tier"] = FAST_SERVICE_TIER.into();
    }
}

fn apply_session_affinity(
    body: &mut Value,
    auth: &mut ResolvedAuth,
    session: &SessionRef,
) -> Result<(), HeaderError> {
    if is_coding_plan(auth) {
        SESSION_AFFINITY.apply(session, body, auth)?;
    }
    Ok(())
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CodexUsage {
    plan_type: Option<String>,
    rate_limit: CodexRateLimit,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CodexRateLimit {
    primary_window: Option<CodexUsageWindow>,
    secondary_window: Option<CodexUsageWindow>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CodexUsageWindow {
    used_percent: Option<f64>,
    limit_window_seconds: Option<u64>,
    reset_at: Option<u64>,
}

pub struct OpenAi {
    compat: OpenAiCompatProvider,
    auth: ManagedAuth,
    system_prefix: Option<String>,
    /// Env / `providers.toml` override for the platform API, resolved once at
    /// construction. Used by the Responses (codex) path only; ChatGPT Coding
    /// Plan OAuth keeps its fixed backend URL.
    resolved_base_url: Option<String>,
}

impl OpenAi {
    pub fn new(timeouts: crate::providers::Timeouts) -> Result<Self, AgentError> {
        Ok(Self {
            auth: ManagedAuth::from_storage(&auth::OAUTH_FLOW)?,
            compat: OpenAiCompatProvider::new(&CONFIG, timeouts),
            resolved_base_url: resolve_openai_base_url(),
            system_prefix: None,
        })
    }

    pub(crate) fn with_auth(
        auth: Arc<Mutex<ResolvedAuth>>,
        timeouts: crate::providers::Timeouts,
    ) -> Self {
        Self {
            resolved_base_url: resolve_openai_base_url(),
            compat: OpenAiCompatProvider::new(&CONFIG, timeouts),
            auth: ManagedAuth::externally_managed(&auth::OAUTH_FLOW, auth),
            system_prefix: None,
        }
    }

    pub(crate) fn with_system_prefix(mut self, prefix: Option<String>) -> Self {
        self.system_prefix = prefix;
        self
    }

    async fn codex_auth(&self) -> Result<ResolvedAuth, AgentError> {
        self.codex_auth_from(self.auth.stored_tokens().await.as_ref())
    }

    fn codex_auth_from(&self, tokens: Option<&OAuthTokens>) -> Result<ResolvedAuth, AgentError> {
        // Prefer OAuth tokens for the ChatGPT Coding Plan backend.
        if let Some(tokens) = tokens {
            return auth::build_coding_plan_resolved(tokens);
        }
        // Fall back to standard API key via the Responses API. Env /
        // providers.toml base_url overrides the platform API only, never the
        // ChatGPT backend above.
        let mut auth = self.auth.current();
        if auth.base_url.is_none() {
            auth.base_url = self
                .resolved_base_url
                .clone()
                .or_else(|| Some(CONFIG.base_url.to_string()));
        }
        Ok(auth)
    }

    async fn fetch_plan_models(&self) -> Result<Vec<ModelInfo>, AgentError> {
        let auth = self.codex_auth().await?;
        let url = format!(
            "{}{PLAN_MODELS_PATH}{CODEX_CLIENT_VERSION}",
            auth::CODING_PLAN_BASE_URL
        );
        parse_plan_models(
            &self.compat.get_text(&auth, &url).await?,
            plan_account_id(&auth),
        )
    }
}

fn usage_percentage(percentage: f64) -> Option<u32> {
    percentage
        .is_finite()
        .then(|| percentage.round().clamp(0.0, 100.0) as u32)
}

fn usage_label(seconds: u64) -> String {
    if seconds == SECONDS_PER_WEEK {
        return "Weekly usage".into();
    }
    if seconds == SECONDS_PER_DAY {
        return "Daily usage".into();
    }
    if seconds.is_multiple_of(SECONDS_PER_DAY) {
        return format!("{}-day usage", seconds / SECONDS_PER_DAY);
    }
    if seconds.is_multiple_of(SECONDS_PER_HOUR) {
        return format!("{}-hour usage", seconds / SECONDS_PER_HOUR);
    }
    format!("{seconds}-second usage")
}

fn usage_limit(window: CodexUsageWindow) -> Option<UsageLimit> {
    Some(UsageLimit {
        label: usage_label(window.limit_window_seconds?),
        percentage: usage_percentage(window.used_percent?),
        reset_at: window
            .reset_at
            .and_then(|seconds| seconds.checked_mul(MILLIS_PER_SECOND)),
        detail: None,
    })
}

impl From<CodexUsage> for ProviderUsage {
    fn from(usage: CodexUsage) -> Self {
        let limits = [
            usage.rate_limit.primary_window,
            usage.rate_limit.secondary_window,
        ]
        .into_iter()
        .flatten()
        .filter_map(usage_limit)
        .collect();
        Self {
            plan: usage.plan_type,
            limits,
            by_model_today: vec![],
        }
    }
}

fn parse_usage(response: &str) -> Result<ProviderUsage, AgentError> {
    let usage: ProviderUsage = serde_json::from_str::<CodexUsage>(response)?.into();
    if usage.plan.is_none() && usage.limits.is_empty() {
        return Err(AgentError::Config {
            message: EMPTY_USAGE_ERROR.into(),
        });
    }
    Ok(usage)
}

fn resolve_openai_base_url() -> Option<String> {
    let config = maki_config::providers::ProvidersConfig::load();
    maki_config::providers::configured_base_url(super::SLUG, config.get(super::SLUG))
}

/// The dialect of the Responses API for a model it serves. `None` sends the
/// model down the chat completions path.
fn plan_effort_dialect<'a>(
    model_id: &str,
    discovered: Option<&'a PlanModelInfo>,
) -> Option<EffortDialect<'a>> {
    discovered
        .map(PlanModelInfo::dialect)
        .or_else(|| responses_dialect(model_id).cloned())
}

/// A ChatGPT login opens only the Codex backend. On the chat completions path
/// its token reaches the platform API, whose 401 reads as a dead login, so a
/// model the listing has not named yet still goes to the Codex backend.
fn routed_dialect<'a>(
    model_id: &str,
    discovered: Option<&'a PlanModelInfo>,
    oauth: bool,
) -> Option<EffortDialect<'a>> {
    plan_effort_dialect(model_id, discovered).or_else(|| oauth.then(|| NEWEST_DIALECT.clone()))
}

pub(super) fn sends_thinking(model: &Model, choice: ThinkingConfig) -> ThinkingConfig {
    let discovered = model_registry::provider_info::<PlanModelInfo>(&CONFIG.slug, &model.id);
    match plan_effort_dialect(&model.id, discovered.as_deref()) {
        Some(dialect) => dialect.sends(choice),
        None => CHAT_THINKING.sends(model, choice),
    }
}

pub(crate) fn thinking_fields_fallback(model: &Model) -> Option<ThinkingFallback> {
    let discovered = model_registry::provider_info::<PlanModelInfo>(&CONFIG.slug, &model.id);
    plan_effort_dialect(&model.id, discovered.as_deref())
        .is_none()
        .then_some(CHAT_THINKING)
}

impl Provider for OpenAi {
    fn stream_message<'a>(
        &'a self,
        model: &'a Model,
        messages: &'a [Message],
        system: &'a str,
        tools: &'a Value,
        event_tx: &'a UnboundedSender<ProviderEvent>,
        opts: RequestOptions,
        session_id: Option<&'a SessionRef>,
    ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
        Box::pin(async move {
            let oauth = self.auth.uses_oauth().await?;
            let mut buf = String::new();
            let system = super::super::with_prefix(&self.system_prefix, system, &mut buf);

            let discovered =
                model_registry::provider_info::<PlanModelInfo>(&CONFIG.slug, &model.id);
            if let Some(dialect) = routed_dialect(&model.id, discovered.as_deref(), oauth) {
                let stream_timeout = self.compat.stream_timeout();
                return self
                    .auth
                    .with_retry(|| async {
                        let mut codex_auth = self.codex_auth().await?;
                        let mut body = super::responses::build_body(
                            model,
                            messages,
                            system,
                            tools,
                            false,
                            super::responses::SystemChannel::DeveloperMessage,
                        );
                        if let Some(session) = session_id {
                            apply_session_affinity(&mut body, &mut codex_auth, session)?;
                        }
                        super::responses::apply_responses_reasoning(
                            &mut body,
                            opts.thinking,
                            model,
                            &dialect,
                        );
                        apply_plan_fast(&mut body, opts.fast, &codex_auth, discovered.as_deref());
                        super::responses::do_stream(
                            self.compat.client(),
                            model,
                            &HeaderMap::new(),
                            &body,
                            event_tx,
                            &codex_auth,
                            stream_timeout,
                        )
                        .await
                    })
                    .await
                    .map_err(with_quoted_reset);
            }

            let top_p = self.auth.current().top_p;
            let mut body =
                self.compat
                    .build_body(model, messages, system, tools, opts.thinking, top_p);
            opts.thinking
                .apply_thinking(&mut body, model, CHAT_THINKING);
            self.auth
                .with_retry(|| async {
                    let auth = self.auth.current();
                    self.compat
                        .do_stream(model, &HeaderMap::new(), &body, event_tx, &auth)
                        .await
                })
                .await
        })
    }

    fn needs_model_discovery(&self) -> bool {
        self.auth.held_tokens().is_some()
    }

    fn prompt_cache_ttl(&self) -> Option<Duration> {
        Some(PROMPT_CACHE_TTL)
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<crate::model::ModelInfo>, AgentError>> {
        Box::pin(async {
            if self.auth.uses_oauth().await? {
                return self.auth.with_retry(|| self.fetch_plan_models()).await;
            }
            self.auth
                .with_retry(|| async {
                    let auth = self.auth.current();
                    self.compat.do_list_models(&auth).await
                })
                .await
        })
    }

    fn fetch_usage(&self) -> BoxFuture<'_, Result<Option<ProviderUsage>, AgentError>> {
        Box::pin(async {
            if !self.auth.uses_oauth().await? {
                return Ok(None);
            }
            self.auth
                .with_retry(|| async {
                    let auth = self.codex_auth().await?;
                    let response = self.compat.get_text(&auth, USAGE_URL).await?;
                    Ok(Some(parse_usage(&response)?))
                })
                .await
        })
    }

    fn refresh_auth(&self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(self.auth.refresh_if_oauth())
    }

    fn reload_auth(&self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(self.auth.reload())
    }

    /// An api-key user gets no opinion at all: stamping `Unsupported` here
    /// would shadow the pricing gate in `Model::supports_fast` for good, and
    /// that gate is not ours to close.
    fn adjust_model(&self, model: &mut Model) {
        let Some(tokens) = self.auth.held_tokens() else {
            return;
        };
        let auth = self.codex_auth_from(Some(&tokens)).ok();
        let info = model_registry::provider_info::<PlanModelInfo>(&CONFIG.slug, &model.id);
        model.supports_fast_override = Some(supports_plan_fast(
            auth.as_ref(),
            info.as_deref(),
            model_registry::discovery_complete(&CONFIG.slug),
        ));
        let declared_window = model_registry::discovered(&CONFIG.slug, &model.id)
            .and_then(|discovered| discovered.context_window);
        let plan_window = plan_context_window(&model.id);
        if declared_window.is_none() && plan_window < model.context_window {
            model.context_window = plan_window;
            model.sources.context_window = FactSource::Default;
        }
    }
}

/// Codex answers a used-up plan window with a 429 that carries no
/// `Retry-After`, only `{"error": {"resets_in_seconds": 8726, "resets_at": …}}`
/// in its body. That reset becomes the error's `quota_reset`, which only the
/// quota wait reads.
fn with_quoted_reset(error: AgentError) -> AgentError {
    match error {
        AgentError::Api {
            status: RATE_LIMITED,
            message,
            retry_after,
            quota_reset: None,
            retry_refused,
        } => AgentError::Api {
            quota_reset: quoted_reset(&message, jiff::Timestamp::now()),
            status: RATE_LIMITED,
            message,
            retry_after,
            retry_refused,
        },
        error => error,
    }
}

fn quoted_reset(body: &str, now: jiff::Timestamp) -> Option<Duration> {
    let value: Value = serde_json::from_str(body).ok()?;
    let error = value.get("error")?;
    if let Some(secs) = error
        .get(RESETS_IN_SECONDS_FIELD)
        .and_then(Value::as_u64)
        .filter(|secs| *secs > 0)
    {
        return Some(Duration::from_secs(secs));
    }
    let reset = error.get(RESETS_AT_FIELD).and_then(Value::as_i64)?;
    let wait = reset
        .checked_sub(now.as_second())
        .filter(|wait| *wait > 0)?;
    u64::try_from(wait).ok().map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use test_case::test_case;

    use super::super::responses;
    use super::*;
    use crate::ThinkingConfig;

    fn static_plan_models() -> Vec<ModelInfo> {
        super::super::SPEC
            .models()
            .iter()
            .flat_map(|e| &e.prefixes)
            .filter(|id| responses_dialect(id).is_some())
            .map(|id| ModelInfo::id_only(id.clone()))
            .collect()
    }

    #[test_case("gpt-7-nova", Some(NEWEST_DIALECT) ; "future_generation_takes_newest_dialect")]
    #[test_case("gpt-6.3-sol", Some(&dialect::GPT_6) ; "unnamed_gpt_6_release")]
    #[test_case("gpt-6.2-astra", Some(&dialect::GPT_6) ; "gpt_6_2")]
    #[test_case("gpt-6-luna", Some(&dialect::GPT_6) ; "gpt_6")]
    #[test_case("gpt-5.6-terra-preview", Some(&dialect::GPT_5_6) ; "gpt_5_6_variant")]
    #[test_case("gpt-5.5", Some(&dialect::CODING_PLAN) ; "gpt_5_5")]
    #[test_case("gpt-5.4-nano", Some(&dialect::CODING_PLAN) ; "gpt_5_4_nano")]
    #[test_case("gpt-5.2", Some(&dialect::CODING_PLAN) ; "gpt_5_2")]
    #[test_case("gpt-5.7-codex", Some(&dialect::CODEX) ; "unnamed_codex")]
    #[test_case("gpt-5.1-codex-mini", Some(&dialect::CODEX_5_1) ; "codex_5_1")]
    #[test_case("gpt-5.1-codex-max", Some(&dialect::CODEX) ; "codex_5_1_max")]
    #[test_case("gpt-5.1", None ; "gpt_5_1_stays_on_chat")]
    #[test_case("gpt-4.1-mini", None ; "gpt_4_1_stays_on_chat")]
    #[test_case("o3", None ; "o_series_stays_on_chat")]
    #[test_case("gpt-latest", None ; "unversioned_id_stays_on_chat")]
    fn responses_dialect_follows_generation(model_id: &str, expected: Option<&EffortDialect>) {
        assert_eq!(responses_dialect(model_id), expected);
    }

    #[test_case(GPT_6_3_ASTRA, 272_000)]
    #[test_case("gpt-6.2-sol", 272_000)]
    #[test_case("gpt-7-nova", 272_000)]
    #[test_case("gpt-5.3-codex", 272_000)]
    #[test_case("gpt-5.6-luna", 372_000)]
    fn plan_context_window_follows_generation(model_id: &str, expected: u32) {
        assert_eq!(plan_context_window(model_id), expected);
    }

    #[test_case("gpt-daybreak-blue", true, Some(NEWEST_DIALECT) ; "oauth_sends_any_model_to_codex")]
    #[test_case("gpt-daybreak-blue", false, None ; "api_key_sends_unknown_model_to_chat")]
    #[test_case("gpt-6.2-sol", false, Some(&dialect::GPT_6) ; "api_key_sends_new_generation_to_responses")]
    fn undiscovered_models_route_by_login(
        model_id: &str,
        oauth: bool,
        expected: Option<&EffortDialect>,
    ) {
        assert_eq!(routed_dialect(model_id, None, oauth).as_ref(), expected);
    }

    #[test_case(ThinkingConfig::Adaptive, "gpt-5.3-codex", "medium" ; "adaptive")]
    #[test_case(ThinkingConfig::Effort(Effort::Minimal), "gpt-5.3-codex", "low" ; "minimal_snaps_to_low_on_codex")]
    #[test_case(ThinkingConfig::Effort(Effort::Low), "gpt-5.3-codex", "low" ; "low")]
    #[test_case(ThinkingConfig::Effort(Effort::Medium), "gpt-5.3-codex", "medium" ; "medium")]
    #[test_case(ThinkingConfig::Effort(Effort::High), "gpt-5.3-codex", "high" ; "high")]
    #[test_case(ThinkingConfig::Effort(Effort::XHigh), "gpt-5.3-codex", "xhigh" ; "xhigh")]
    #[test_case(ThinkingConfig::Effort(Effort::Max), "gpt-5.3-codex", "xhigh" ; "max_snaps_to_xhigh_on_codex")]
    #[test_case(ThinkingConfig::Effort(Effort::XHigh), "gpt-5.1-codex", "high" ; "xhigh_snaps_to_high_on_5_1")]
    #[test_case(ThinkingConfig::Effort(Effort::XHigh), "gpt-5.1-codex-max", "xhigh" ; "xhigh_passes_through_on_5_1_max")]
    #[test_case(ThinkingConfig::Effort(Effort::Minimal), "gpt-5.5", "minimal" ; "minimal_passes_through_on_5_5")]
    #[test_case(ThinkingConfig::Off, "gpt-5.5", "none" ; "off_is_explicit_on_5_5")]
    #[test_case(ThinkingConfig::Effort(Effort::Max), "gpt-5.5", "xhigh" ; "max_snaps_to_xhigh_on_5_5")]
    #[test_case(ThinkingConfig::Effort(Effort::Minimal), "gpt-5.6-sol", "minimal" ; "minimal_passes_through_on_5_6_sol")]
    #[test_case(ThinkingConfig::Off, "gpt-5.6-sol", "none" ; "off_is_explicit_on_5_6_sol")]
    #[test_case(ThinkingConfig::Effort(Effort::Max), "gpt-5.6-sol", "max" ; "max_passes_through_on_5_6_sol")]
    #[test_case(ThinkingConfig::Effort(Effort::Max), "gpt-5.6-terra", "max" ; "max_passes_through_on_5_6_terra")]
    #[test_case(ThinkingConfig::Effort(Effort::Max), "gpt-5.6-luna", "max" ; "max_passes_through_on_5_6_luna")]
    #[test_case(ThinkingConfig::Effort(Effort::Max), "gpt-6-sol", "max" ; "max_passes_through_on_6_sol")]
    #[test_case(ThinkingConfig::Effort(Effort::Minimal), "gpt-6-sol", "low" ; "minimal_snaps_to_low_on_6_sol")]
    #[test_case(ThinkingConfig::Effort(Effort::Max), "gpt-6-luna", "max" ; "max_passes_through_on_6_luna")]
    #[test_case(ThinkingConfig::Effort(Effort::Minimal), "gpt-6-luna", "low" ; "minimal_snaps_to_low_on_6_luna")]
    #[test_case(ThinkingConfig::Effort(Effort::Max), "gpt-6-astra", "max" ; "max_passes_through_on_6_astra")]
    #[test_case(ThinkingConfig::Effort(Effort::Minimal), "gpt-6-astra", "low" ; "minimal_snaps_to_low_on_6_astra")]
    #[test_case(ThinkingConfig::Adaptive, "gpt-6-astra", "medium" ; "adaptive_on_6_astra")]
    fn responses_reasoning_uses_responses_effort_object(
        thinking: ThinkingConfig,
        model_id: &str,
        expected: &str,
    ) {
        let model = Model::from_spec(&format!("openai/{model_id}")).unwrap();
        let mut body = json!({});
        responses::apply_responses_reasoning(
            &mut body,
            thinking,
            &model,
            responses_dialect(&model.id).unwrap(),
        );
        assert_eq!(body["reasoning"]["effort"], expected);
        assert!(body.get("reasoning_effort").is_none());
    }

    #[test_case("gpt-5.3-codex")]
    #[test_case("gpt-6-sol")]
    #[test_case("gpt-6-luna")]
    #[test_case("gpt-6-astra")]
    fn responses_reasoning_omits_effort_when_disabled(model_id: &str) {
        let model = Model::from_spec(&format!("openai/{model_id}")).unwrap();
        let mut body = json!({});
        responses::apply_responses_reasoning(
            &mut body,
            ThinkingConfig::Off,
            &model,
            responses_dialect(&model.id).unwrap(),
        );
        assert!(body.get("reasoning").is_none());
    }

    const PLAN_MODELS_RESPONSE: &str = r#"{
        "models": [
            {
                "slug": "gpt-7-nova",
                "visibility": "list",
                "context_window": 300000,
                "default_reasoning_level": "low",
                "supported_reasoning_levels": [
                    {"effort": "low", "description": ""},
                    {"effort": "medium", "description": ""},
                    {"effort": "max", "description": ""},
                    {"effort": "ultra", "description": ""}
                ],
                "input_modalities": ["text", "image"]
            },
            {
                "slug": "gpt-5.5",
                "visibility": "list",
                "context_window": 272000,
                "supported_reasoning_levels": [
                    {"effort": "none", "description": ""},
                    {"effort": "high", "description": ""}
                ],
                "input_modalities": ["text"]
            },
            {"slug": "gpt-5.1-codex", "visibility": "hide", "supported_reasoning_levels": []}
        ]
    }"#;

    const ACCOUNT_ID: &str = "account-a";
    const LISTED_PLAN_MODEL: &str = "gpt-5.5";
    const OTHER_ACCOUNT_ID: &str = "account-b";

    fn plan_auth(oauth: bool, account_id: Option<&str>) -> ResolvedAuth {
        ResolvedAuth::for_test(
            oauth.then(|| auth::CODING_PLAN_BASE_URL.into()),
            account_id
                .map(|id| (ACCOUNT_ID_HEADER.into(), id.into()))
                .into_iter()
                .collect(),
        )
    }

    fn plan_info(info: &ModelInfo) -> Arc<PlanModelInfo> {
        info.provider_info
            .clone()
            .unwrap()
            .downcast::<PlanModelInfo>()
            .unwrap()
    }

    #[test]
    fn plan_models_keep_listed_models_with_declared_metadata() {
        let models = parse_plan_models(PLAN_MODELS_RESPONSE, Some(ACCOUNT_ID)).unwrap();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["gpt-7-nova", "gpt-5.5"]);

        let nova = &models[0];
        assert_eq!(nova.context_window, Some(300_000));
        assert_eq!(nova.supports_vision, Some(true));
        assert_eq!(nova.supports_thinking, Some(true));
        assert_eq!(
            *plan_info(nova),
            PlanModelInfo {
                efforts: vec![Effort::Low, Effort::Medium, Effort::Max],
                adaptive: Some(Effort::Low),
                off: false,
                supports_fast: false,
                account_id: Some(ACCOUNT_ID.into()),
            }
        );

        let gpt_5_5 = &models[1];
        assert_eq!(gpt_5_5.supports_vision, Some(false));
        assert_eq!(
            *plan_info(gpt_5_5),
            PlanModelInfo {
                efforts: vec![Effort::High],
                adaptive: None,
                off: true,
                supports_fast: false,
                account_id: Some(ACCOUNT_ID.into()),
            }
        );
    }

    #[test_case(json!({}), false ; "missing_metadata")]
    #[test_case(json!({"service_tiers": []}), false ; "empty_tiers")]
    #[test_case(json!({"service_tiers": [{"id": "flex"}]}), false ; "other_tier")]
    #[test_case(json!({"service_tiers": [{"id": "priority"}]}), true ; "priority_tier")]
    #[test_case(json!({"additional_speed_tiers": ["fast"]}), false ; "legacy_fast_is_not_priority")]
    fn plan_models_parse_fast_capability(metadata: Value, expected: bool) {
        let mut model = metadata;
        model["slug"] = "gpt-7-nova".into();
        model["visibility"] = LISTED_VISIBILITY.into();
        let response = json!({"models": [model]}).to_string();
        let models = parse_plan_models(&response, Some(ACCOUNT_ID)).unwrap();
        assert_eq!(plan_info(&models[0]).supports_fast, expected);
    }

    /// A zero would become the session's window and compact every turn, so it
    /// counts as undeclared and `adjust_model` falls back to the plan window.
    #[test_case(json!(300_000), Some(300_000) ; "declared")]
    #[test_case(json!(0), None ; "zero_is_undeclared")]
    #[test_case(Value::Null, None ; "null_is_undeclared")]
    fn plan_models_parse_context_window(window: Value, expected: Option<u32>) {
        let model = json!({
            "slug": "gpt-7-nova",
            "visibility": LISTED_VISIBILITY,
            "context_window": window,
        });
        let response = json!({"models": [model]}).to_string();
        let models = parse_plan_models(&response, Some(ACCOUNT_ID)).unwrap();
        assert_eq!(models[0].context_window, expected);
    }

    #[test_case("gpt-6.3-astra", 872_000, 872_000 ; "plan_maximum")]
    #[test_case("gpt-6.3-astra", 0, 272_000 ; "zero_is_undeclared")]
    #[test_case("gpt-6.2-astra", 872_000, 272_000 ; "other_models_keep_the_default")]
    fn astra_plan_limit(slug: &str, max: u32, expected: u32) {
        let model = json!({
            "slug": slug,
            "visibility": LISTED_VISIBILITY,
            "context_window": 272_000,
            "max_context_window": max,
        });
        let response = json!({"models": [model]}).to_string();
        let models = parse_plan_models(&response, Some(ACCOUNT_ID)).unwrap();
        assert_eq!(models[0].context_window, Some(expected));
    }

    fn plan_model_info(supports_fast: bool) -> PlanModelInfo {
        PlanModelInfo {
            efforts: vec![Effort::High],
            adaptive: Some(Effort::High),
            off: false,
            supports_fast,
            account_id: Some(ACCOUNT_ID.into()),
        }
    }

    #[test_case("discovered-thinking-model" ; "opaque_id")]
    #[test_case("gpt-4.5-unlisted" ; "gpt_id_on_chat_completions_by_default")]
    fn discovered_responses_routes_ignore_native_fields(model_id: &str) {
        let mut model = Model::from_spec(&format!("{}/{model_id}", CONFIG.slug)).unwrap();
        model.thinking_fields = Some(Box::new(
            serde_json::from_value(json!({"adaptive": {"enable_thinking": true}})).unwrap(),
        ));
        assert!(model.effective_thinking_fields().is_some());
        model_registry::set_known_models(
            &CONFIG.slug,
            vec![ModelInfo {
                id: model_id.into(),
                provider_info: Some(Arc::new(plan_model_info(false))),
                ..ModelInfo::default()
            }],
        );
        assert!(model.effective_thinking_fields().is_none());
        assert!(!model.thinking_options().is_empty());
    }

    #[test_case(true, Some(ACCOUNT_ID), None, false, FastSupport::Pending ; "oauth_waits_for_discovery")]
    #[test_case(true, Some(ACCOUNT_ID), None, true, FastSupport::Unsupported ; "completed_without_model_metadata")]
    #[test_case(true, Some(ACCOUNT_ID), Some(true), true, FastSupport::Supported ; "oauth_supported")]
    #[test_case(true, Some(ACCOUNT_ID), Some(false), true, FastSupport::Unsupported ; "oauth_unsupported")]
    #[test_case(false, Some(ACCOUNT_ID), None, false, FastSupport::Unsupported ; "api_without_discovery")]
    #[test_case(false, Some(ACCOUNT_ID), Some(true), true, FastSupport::Unsupported ; "api_ignores_plan_support")]
    #[test_case(true, None, None, false, FastSupport::Unsupported ; "missing_account_never_pends")]
    fn plan_fast_support(
        oauth: bool,
        account_id: Option<&str>,
        supported: Option<bool>,
        discovery_complete: bool,
        expected: FastSupport,
    ) {
        let info = supported.map(plan_model_info);
        let auth = plan_auth(oauth, account_id);
        assert_eq!(
            supports_plan_fast(Some(&auth), info.as_ref(), discovery_complete),
            expected
        );
    }

    /// Once the listing lands, a model it never mentioned is a definite no.
    /// Staying `Pending` forever would leave `/fast` stuck flashing "soon".
    #[test_case("fast-static-fallback", static_plan_models() ; "static_fallback")]
    #[test_case("fast-omitted-model", parse_plan_models(PLAN_MODELS_RESPONSE, Some(ACCOUNT_ID)).unwrap() ; "model_omitted")]
    fn completed_listing_without_fast_metadata(provider: &str, models: Vec<ModelInfo>) {
        let auth = plan_auth(true, Some(ACCOUNT_ID));
        assert_eq!(
            supports_plan_fast(
                Some(&auth),
                None,
                model_registry::discovery_complete(provider)
            ),
            FastSupport::Pending
        );
        model_registry::set_known_models(provider, models);
        let info = model_registry::provider_info::<PlanModelInfo>(provider, LISTED_PLAN_MODEL);
        assert_eq!(
            supports_plan_fast(
                Some(&auth),
                info.as_deref(),
                model_registry::discovery_complete(provider),
            ),
            FastSupport::Unsupported
        );
    }

    #[test_case(Some(ACCOUNT_ID), Some(ACCOUNT_ID), FastSupport::Supported ; "matching_account")]
    #[test_case(Some(ACCOUNT_ID), Some(OTHER_ACCOUNT_ID), FastSupport::Unsupported ; "changed_account")]
    #[test_case(None, Some(ACCOUNT_ID), FastSupport::Unsupported ; "missing_current_account")]
    #[test_case(Some(ACCOUNT_ID), None, FastSupport::Unsupported ; "missing_discovery_account")]
    #[test_case(Some(""), Some(""), FastSupport::Unsupported ; "empty_accounts_do_not_match")]
    fn plan_fast_scopes_discovery_to_account(
        current_account: Option<&str>,
        discovered_account: Option<&str>,
        expected: FastSupport,
    ) {
        let response = json!({"models": [{
            "slug": "gpt-7-nova",
            "visibility": LISTED_VISIBILITY,
            "service_tiers": [{"id": FAST_SERVICE_TIER}]
        }]})
        .to_string();
        let models = parse_plan_models(&response, discovered_account).unwrap();
        let info = plan_info(&models[0]);
        let auth = plan_auth(true, current_account);
        assert_eq!(supports_plan_fast(Some(&auth), Some(&info), true), expected);
        let mut body = json!({});
        apply_plan_fast(&mut body, true, &auth, Some(&info));
        assert_eq!(
            body["service_tier"].as_str(),
            (expected == FastSupport::Supported).then_some(FAST_SERVICE_TIER)
        );
    }

    /// Fast has to survive the whole trip: the option gate, then the body. And
    /// when it is off, the request must come out byte for byte like it always
    /// did, so nothing sneaks into a plain call.
    #[test_case(true, true, true, true ; "eligible_oauth")]
    #[test_case(false, true, true, false ; "disabled")]
    #[test_case(true, false, true, false ; "api_key")]
    #[test_case(true, true, false, false ; "unsupported")]
    fn plan_fast_requires_enabled_eligible_subscription(
        fast: bool,
        oauth: bool,
        supported: bool,
        expected: bool,
    ) {
        let info = plan_model_info(supported);
        let mut model = Model::from_spec("openai/gpt-5.5").unwrap();
        let auth = plan_auth(oauth, Some(ACCOUNT_ID));
        model.supports_fast_override = Some(supports_plan_fast(Some(&auth), Some(&info), true));
        let opts = RequestOptions {
            thinking: ThinkingConfig::Adaptive,
            fast,
            ..Default::default()
        };
        assert_eq!(opts.clamped(&model).fast, expected);
        let mut body = responses::build_body(
            &model,
            &[],
            "",
            &json!([]),
            false,
            responses::SystemChannel::DeveloperMessage,
        );
        responses::apply_responses_reasoning(
            &mut body,
            opts.thinking,
            &model,
            responses_dialect(&model.id).unwrap(),
        );
        let standard = body.clone();
        apply_plan_fast(&mut body, fast, &auth, Some(&info));
        assert_eq!(
            body["service_tier"].as_str(),
            expected.then_some(FAST_SERVICE_TIER)
        );
        body.as_object_mut().unwrap().remove("service_tier");
        assert_eq!(body, standard);
    }

    #[test_case(true ; "coding_plan")]
    #[test_case(false ; "api_key")]
    fn session_affinity_keys_only_coding_plan_requests(oauth: bool) {
        let session = SessionRef::generate();
        let expected = oauth.then_some(session.as_str());
        let mut auth = plan_auth(oauth, Some(ACCOUNT_ID));
        let mut body = json!({});
        apply_session_affinity(&mut body, &mut auth, &session).unwrap();
        assert_eq!(body[PROMPT_CACHE_KEY_FIELD].as_str(), expected);
        for header in SESSION_AFFINITY_HEADERS {
            assert_eq!(auth.header(header), expected, "{header}");
        }
    }

    #[test_case("{}")]
    #[test_case(r#"{"models": [{"slug": "x", "visibility": "hide"}]}"#)]
    fn plan_models_reject_responses_without_visible_models(response: &str) {
        assert_eq!(
            parse_plan_models(response, Some(ACCOUNT_ID))
                .unwrap_err()
                .to_string(),
            EMPTY_MODELS_ERROR
        );
    }

    #[test_case(0, ThinkingConfig::Adaptive, Some("low") ; "adaptive_uses_backend_default")]
    #[test_case(0, ThinkingConfig::Effort(Effort::XHigh), Some("medium") ; "undeclared_level_snaps_to_declared")]
    #[test_case(0, ThinkingConfig::Off, None ; "undeclared_none_omits_reasoning")]
    #[test_case(1, ThinkingConfig::Off, Some("none") ; "declared_none_is_sent")]
    fn discovered_dialect_speaks_declared_levels(
        index: usize,
        thinking: ThinkingConfig,
        expected: Option<&str>,
    ) {
        let models = parse_plan_models(PLAN_MODELS_RESPONSE, Some(ACCOUNT_ID)).unwrap();
        let info = plan_info(&models[index]);
        let model = Model::from_spec(&format!("openai/{}", models[index].id)).unwrap();
        let mut body = json!({});
        responses::apply_responses_reasoning(&mut body, thinking, &model, &info.dialect());
        assert_eq!(body["reasoning"]["effort"].as_str(), expected);
    }

    #[test]
    fn codex_usage_parses_quota_windows() {
        const RESPONSE: &str = r#"{
            "plan_type": "pro",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 12.6,
                    "limit_window_seconds": 18000,
                    "reset_at": 1760000000
                },
                "secondary_window": {
                    "used_percent": 120,
                    "limit_window_seconds": 604800,
                    "reset_at": 1760100000
                }
            }
        }"#;
        let usage = parse_usage(RESPONSE).unwrap();
        assert_eq!(usage.plan.as_deref(), Some("pro"));
        assert_eq!(
            usage.limits,
            vec![
                UsageLimit {
                    label: "5-hour usage".into(),
                    percentage: Some(13),
                    reset_at: Some(1_760_000_000_000),
                    detail: None,
                },
                UsageLimit {
                    label: "Weekly usage".into(),
                    percentage: Some(100),
                    reset_at: Some(1_760_100_000_000),
                    detail: None,
                },
            ]
        );
    }

    #[test]
    fn codex_usage_skips_incomplete_windows() {
        const RESPONSE: &str = r#"{
            "rate_limit": {
                "primary_window": {"used_percent": 10},
                "secondary_window": {"used_percent": -2, "limit_window_seconds": 86400}
            }
        }"#;
        let usage = parse_usage(RESPONSE).unwrap();
        assert_eq!(
            usage.limits,
            vec![UsageLimit {
                label: "Daily usage".into(),
                percentage: Some(0),
                reset_at: None,
                detail: None,
            }]
        );
    }

    #[test_case("{}")]
    #[test_case(r#"{"rate_limit": {}}"#)]
    fn codex_usage_rejects_empty_responses(response: &str) {
        assert_eq!(
            parse_usage(response).unwrap_err().to_string(),
            EMPTY_USAGE_ERROR
        );
    }

    const QUOTED_NOW_SECS: i64 = 1_797_000_000;
    const RESETS_IN_BODY: &str = r#"{"error":{"type":"usage_limit_reached","resets_at":1797793413,"limit_window_minutes":10080,"resets_in_seconds":482452}}"#;
    const RESETS_AT_ONLY_BODY: &str =
        r#"{"error":{"type":"usage_limit_reached","resets_at":1797003600}}"#;
    const PAST_RESET_BODY: &str =
        r#"{"error":{"type":"usage_limit_reached","resets_at":1796990000}}"#;

    #[test_case(RESETS_IN_BODY, Some(482_452) ; "resets_in_seconds_wins")]
    #[test_case(RESETS_AT_ONLY_BODY, Some(3_600) ; "resets_at_counts_from_now")]
    #[test_case(PAST_RESET_BODY, None ; "a_past_reset_quotes_nothing")]
    #[test_case("rate limited", None ; "a_plain_body_quotes_nothing")]
    fn codex_quoted_reset_is_read_from_the_body(body: &str, expected_secs: Option<u64>) {
        let now = jiff::Timestamp::from_second(QUOTED_NOW_SECS).unwrap();
        assert_eq!(
            quoted_reset(body, now),
            expected_secs.map(Duration::from_secs)
        );
    }

    #[test_case(429, true ; "a_quota_429_carries_the_reset")]
    #[test_case(500, false ; "another_status_is_left_alone")]
    fn codex_quoted_reset_goes_to_quota_reset_only(status: u16, quoted: bool) {
        let error = with_quoted_reset(AgentError::api(status, RESETS_IN_BODY));

        assert_eq!(error.retry_after(), None);
        assert_eq!(error.quota_reset().is_some(), quoted);
    }
}
