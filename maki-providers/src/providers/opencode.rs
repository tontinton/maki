use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use maki_storage::StateDir;
use maki_storage::auth::load_provider_credentials;
use maki_storage::blocking;
use maki_storage::id::SessionRef;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::OnceCell;
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::timeout;
use tracing::debug;
use url::Url;

use crate::model::{Model, ModelFamily, ModelInfo, ModelPricing};
use crate::provider::{BoxFuture, Provider};
use crate::providers::catalog::{
    CatalogAuth, CatalogData, CatalogMeta, CatalogTransport, EndpointType, FreeTier, ProviderData,
    ProviderQuirks, UsageEndpoint, has_image_modality, published_limit, sends_if_available,
    shared_catalog,
};
use crate::spec::{
    AuthDoc, Build, CatalogDoc, GENERIC_DISCOVERY_NOTE, GeneratedDocs, NO_CURATED_MODELS, Native,
    ProviderSpec,
};
use crate::{
    AgentError, Message, ProviderEvent, ProviderUsage, RequestOptions, StreamResponse,
    ThinkingConfig, UsageLimit,
};

use super::codec::SessionCarrier;
use super::plugin::HTTPS_SCHEME;
use super::{ResolvedAuth, Timeouts, with_prefix};

/// Zen lives under the bare `opencode` models.dev entry; Go has its own.
pub(crate) const ZEN_SLUG: &str = "opencode";
pub(crate) const GO_SLUG: &str = "opencode-go";
pub(crate) const SLUGS: &[&str] = &[ZEN_SLUG, GO_SLUG];

const ZEN_DISPLAY_NAME: &str = "Opencode Zen";
const GO_DISPLAY_NAME: &str = "Opencode Go";
const ENV_VAR: &str = "OPENCODE_API_KEY";
const ZEN_API_URL: &str = "https://opencode.ai/zen/v1";
const GO_API_URL: &str = "https://opencode.ai/zen/go/v1";
const ZEN_FEATURES: &str = "Dynamically discovered models via [models.dev](https://models.dev/) + all the models provided by Opencode Zen API";
const GO_FEATURES: &str = "Models discovered from the Opencode Go API, with metadata from [models.dev](https://models.dev/)";
const GO_DISCOVERY_NOTE: &str = "No hardcoded model catalog. Use any model ID supported by this provider. An API key is required.";
const CATALOG_UNAVAILABLE: &str = "the models.dev catalog is unavailable";
const CONSOLE_MODELS_PATH: &str = "/console/api/v1/models";
const OPENCODE_ORIGIN: &str = "https://opencode.ai";
const OPENCODE_HOST: &str = "opencode.ai";
const CONSOLE_PROVIDER_PREFIX: &str = "console-";
/// Most users have nothing connected in the Console, so a slow one must not
/// hold up the models everybody has. Well below the wait for a whole listing.
const CONSOLE_LISTING_WAIT: Duration = Duration::from_secs(3);
const CHAT_COMPLETIONS_PROTOCOL: &str = "chat-completions";
const MESSAGES_PROTOCOL: &str = "messages";
const CHAT_TYPE: &str = "chat";

const FREE_MODELS_NOTE: &str = r#"With an API key, models you connected in the OpenCode Console show up as `opencode/console-<connection>/<model>`.

Free models are hidden by default. They need no API key. To list them, add this to [`providers.toml`](#providers-toml):

```toml
[opencode]
enable_free_models = true
```"#;

const GO_FREE_MODELS_NOTE: &str = "Free models are hidden by default. To list them, set `enable_free_models = true` under `[opencode]`, the same key as for [Opencode Zen](#opencode-zen). It has no effect under `[opencode-go]`.";

/// Neither Opencode slug is a `maki auth login` target, so neither carries a
/// `login` row.
pub(crate) const ZEN_SPEC: ProviderSpec = ProviderSpec {
    slug: ZEN_SLUG,
    display_name: ZEN_DISPLAY_NAME,
    api_key_env: ENV_VAR,
    family: ModelFamily::Generic,
    supports_thinking: true,
    supports_deferred_tools: false,
    supports_fast: false,
    fast_exclude_prefixes: &[],
    sends_thinking,
    thinking_fields_fallback: |_| None,
    accepts_arbitrary_models: true,
    catalog_is_authoritative: false,
    fallback_max_output: Some(128_000),
    fallback_context_window: 256_000,
    models_toml: NO_CURATED_MODELS,
    pricing_schedule: None,
    build: Build::Native(Native {
        new: create,
        with_auth: create_with_auth,
    }),
    aperture: None,
    login: None,
    docs: GeneratedDocs {
        api_urls: &[ZEN_API_URL],
        features: Some(ZEN_FEATURES),
        auth: AuthDoc::EnvVar,
        catalog: CatalogDoc::Discovered(GENERIC_DISCOVERY_NOTE),
        trailing_notes: &[FREE_MODELS_NOTE],
    },
};

pub(crate) const GO_SPEC: ProviderSpec = ProviderSpec {
    slug: GO_SLUG,
    display_name: GO_DISPLAY_NAME,
    api_key_env: ENV_VAR,
    family: ModelFamily::Generic,
    supports_thinking: false,
    supports_deferred_tools: false,
    supports_fast: false,
    fast_exclude_prefixes: &[],
    sends_thinking: |_, choice| sends_if_available(GO_SLUG, choice),
    thinking_fields_fallback: |_| None,
    accepts_arbitrary_models: true,
    catalog_is_authoritative: false,
    fallback_max_output: Some(64_000),
    fallback_context_window: 128_000,
    models_toml: NO_CURATED_MODELS,
    pricing_schedule: None,
    build: Build::Catalog,
    aperture: None,
    login: None,
    docs: GeneratedDocs {
        api_urls: &[GO_API_URL],
        features: Some(GO_FEATURES),
        auth: AuthDoc::EnvVar,
        catalog: CatalogDoc::Discovered(GO_DISCOVERY_NOTE),
        trailing_notes: &[GO_FREE_MODELS_NOTE],
    },
};

/// Zen ids name the sub-provider that serves them, as
/// [`Opencode::stream_message`] reads them.
fn sends_thinking(model: &Model, choice: ThinkingConfig) -> ThinkingConfig {
    let sub_provider = model
        .id
        .split_once('/')
        .map_or(ZEN_SLUG, |(sub_provider, _)| sub_provider);
    sends_if_available(sub_provider, choice)
}

fn create(timeouts: Timeouts) -> Result<Box<dyn Provider>, AgentError> {
    Ok(Box::new(Opencode::new(timeouts)))
}

fn create_with_auth(
    auth: Arc<Mutex<ResolvedAuth>>,
    timeouts: Timeouts,
    system_prefix: Option<String>,
) -> Box<dyn Provider> {
    Box::new(Opencode::with_auth(auth, timeouts).with_system_prefix(system_prefix))
}

/// OpenCode asked clients to send one stable ID per conversation and warned
/// that requests without it may start failing:
/// https://github.com/tontinton/maki/issues/935
const SESSION_HEADERS: &[Cow<'static, str>] = &[Cow::Borrowed("x-opencode-session")];
const PUBLIC_KEY: &str = "public";

const FREE_TIER: Option<FreeTier> = Some(FreeTier {
    public_key: PUBLIC_KEY,
    config_slug: ZEN_SLUG,
});

/// Headers only: the OpenCode wires are OpenAI-compatible and carry no body
/// field for a session.
const SESSION_CARRIER: SessionCarrier = SessionCarrier {
    headers: Cow::Borrowed(SESSION_HEADERS),
    body_field: None,
};

/// Only Go has a quota endpoint; OpenCode themselves expose subscription
/// usage on `/zen/go/v1/usage` and nothing on the Zen base.
pub(crate) const ZEN_QUIRKS: ProviderQuirks = ProviderQuirks {
    free_tier: FREE_TIER,
    session_id: SESSION_CARRIER,
    usage: None,
    lists_models: false,
};

pub(crate) const GO_QUIRKS: ProviderQuirks = ProviderQuirks {
    free_tier: FREE_TIER,
    session_id: SESSION_CARRIER,
    usage: Some(GO_USAGE),
    lists_models: true,
};

const GO_USAGE: UsageEndpoint = UsageEndpoint {
    url: "https://opencode.ai/zen/go/v1/usage",
    parse: parse_usage,
};

/// Plan quotas, served on 401 as well as 429. They clear on a weekly or monthly
/// boundary, so retrying or rotating keys only burns time. OpenCode's genuinely
/// short-lived per-minute cap is `RateLimitError` and is deliberately absent.
const QUOTA_ERROR_TYPES: [&str; 6] = [
    "CreditsError",
    "MonthlyLimitError",
    "UserLimitError",
    "FreeUsageLimitError",
    "GoUsageLimitError",
    "BlackUsageLimitError",
];

/// Types that arrive on 401 without the token being stale: `ModelError` covers
/// "trial ended", "model disabled" and "no provider available", none of which a
/// fresh login fixes and none of which is a usage cap.
const NON_LOGIN_ERROR_TYPES: [&str; 1] = ["ModelError"];

pub(crate) const QUOTA_FALLBACK_MESSAGE: &str = "provider usage limit reached";
pub(crate) const NON_LOGIN_FALLBACK_MESSAGE: &str = "model unavailable, check your OpenCode plan";

type ConsoleCatalog = HashMap<String, ConsoleProvider>;

#[derive(Deserialize)]
struct ConsoleProvider {
    #[serde(default)]
    models: HashMap<String, ConsoleModel>,
}

#[derive(Deserialize)]
struct ConsoleModel {
    #[serde(rename = "type")]
    kind: Option<String>,
    limit: Option<ConsoleLimit>,
    cost: Option<ConsoleCost>,
    modalities: Option<ConsoleModalities>,
    capabilities: Option<ConsoleCapabilities>,
    #[serde(default)]
    api: HashMap<String, ConsoleApi>,
}

#[derive(Deserialize)]
struct ConsoleLimit {
    context: Option<u32>,
    output: Option<u32>,
}

#[derive(Deserialize)]
struct ConsoleCost {
    text: Option<ConsoleTextCost>,
}

#[derive(Deserialize)]
struct ConsoleTextCost {
    input: Option<ConsoleInputCost>,
    output: Option<ConsoleOutputCost>,
}

#[derive(Deserialize)]
struct ConsoleInputCost {
    price: Option<f64>,
    cache: Option<ConsoleCacheCost>,
}

#[derive(Deserialize)]
struct ConsoleOutputCost {
    price: Option<f64>,
}

#[derive(Deserialize)]
struct ConsoleCacheCost {
    read: Option<f64>,
    write: Option<Value>,
}

#[derive(Deserialize)]
struct ConsoleModalities {
    #[serde(default)]
    input: Vec<String>,
}

#[derive(Deserialize)]
struct ConsoleCapabilities {
    reasoning: Option<ConsoleReasoning>,
}

#[derive(Deserialize)]
struct ConsoleReasoning {
    supported: Option<bool>,
}

#[derive(Deserialize)]
struct ConsoleApi {
    base_url: Option<String>,
}

impl ConsoleModel {
    fn is_chat(&self) -> bool {
        self.kind.as_deref().is_none_or(|kind| kind == CHAT_TYPE)
    }

    fn route(&self) -> Option<(EndpointType, &str)> {
        [
            (CHAT_COMPLETIONS_PROTOCOL, EndpointType::ChatCompletions),
            (MESSAGES_PROTOCOL, EndpointType::Messages),
        ]
        .into_iter()
        .find_map(|(protocol, api_format)| {
            let base_url = self
                .api
                .get(protocol)?
                .base_url
                .as_deref()?
                .trim_end_matches('/');
            if !may_receive_key(base_url) {
                debug!(
                    base_url,
                    "skipping OpenCode Console route: not https on an OpenCode host"
                );
                return None;
            }
            Some((api_format, base_url))
        })
    }

    fn meta(&self) -> CatalogMeta {
        let text = self.cost.as_ref().and_then(|cost| cost.text.as_ref());
        let input = text.and_then(|text| text.input.as_ref());
        let cache = input.and_then(|input| input.cache.as_ref());
        CatalogMeta {
            context: published_limit(self.limit.as_ref().and_then(|limit| limit.context)),
            output: published_limit(self.limit.as_ref().and_then(|limit| limit.output)),
            pricing: text.map(|text| {
                ModelPricing::per_million(
                    input.and_then(|input| input.price).unwrap_or(0.0),
                    text.output
                        .as_ref()
                        .and_then(|output| output.price)
                        .unwrap_or(0.0),
                    cache
                        .and_then(|cache| cache.write.as_ref())
                        .and_then(cache_write_price)
                        .unwrap_or(0.0),
                    cache.and_then(|cache| cache.read).unwrap_or(0.0),
                )
            }),
            supports_thinking: self
                .capabilities
                .as_ref()
                .and_then(|capabilities| capabilities.reasoning.as_ref())
                .and_then(|reasoning| reasoning.supported),
            supports_vision: self
                .modalities
                .as_ref()
                .map(|modalities| has_image_modality(&modalities.input)),
        }
    }
}

/// The Console names the URL each model is called at, and the user's key goes
/// with the call, so only OpenCode's own hosts over TLS are trusted with it.
fn may_receive_key(base_url: &str) -> bool {
    Url::parse(base_url).is_ok_and(|url| {
        url.scheme() == HTTPS_SCHEME
            && url
                .host_str()
                .and_then(|host| host.strip_suffix(OPENCODE_HOST))
                .is_some_and(|subdomain| subdomain.is_empty() || subdomain.ends_with('.'))
    })
}

fn cache_write_price(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::Object(tiers) => tiers.values().filter_map(Value::as_f64).reduce(f64::min),
        _ => None,
    }
}

fn console_models_url(base_url: Option<&str>) -> String {
    let origin = base_url
        .and_then(|base| Url::parse(base).ok())
        .map(|url| url.origin().ascii_serialization())
        .filter(|origin| origin != "null")
        .unwrap_or_else(|| OPENCODE_ORIGIN.to_owned());
    format!("{origin}{CONSOLE_MODELS_PATH}")
}

fn console_models_info(console: &ConsoleCatalog) -> Vec<ModelInfo> {
    console
        .iter()
        .filter(|(provider_id, _)| provider_id.starts_with(CONSOLE_PROVIDER_PREFIX))
        .flat_map(|(provider_id, provider)| {
            provider
                .models
                .iter()
                .filter(move |(_, model)| model.is_chat() && model.route().is_some())
                .map(move |(model_id, model)| {
                    let id = format!("{provider_id}/{model_id}");
                    model.meta().model_info(&id)
                })
        })
        .collect()
}

pub struct Opencode {
    transport: CatalogTransport,
    auth: Option<Arc<Mutex<ResolvedAuth>>>,
    system_prefix: Option<String>,
    console: OnceCell<ConsoleCatalog>,
}

impl Opencode {
    pub fn new(timeouts: Timeouts) -> Self {
        Self {
            transport: CatalogTransport::new(timeouts),
            auth: None,
            system_prefix: None,
            console: OnceCell::new(),
        }
    }

    pub(crate) fn with_auth(auth: Arc<Mutex<ResolvedAuth>>, timeouts: Timeouts) -> Self {
        Self {
            auth: Some(auth),
            ..Self::new(timeouts)
        }
    }

    pub(crate) fn with_system_prefix(mut self, prefix: Option<String>) -> Self {
        self.system_prefix = prefix;
        self
    }

    async fn catalog_auth(
        &self,
        catalog: &'static CatalogData,
        provider_data: &'static ProviderData,
    ) -> Result<CatalogAuth, AgentError> {
        if let Some(auth) = self
            .auth
            .clone()
            .filter(|_| SLUGS.contains(&provider_data.slug.as_str()))
        {
            let mut auth = auth.lock().unwrap().clone();
            if auth.base_url.is_none() {
                auth.base_url = provider_data.base_url.clone();
            }
            return Ok(CatalogAuth::Keyed(auth));
        }
        blocking(move || {
            provider_data.catalog_auth(&catalog.state_dir, provider_data.free_models_enabled())
        })
        .await
    }

    async fn console_models(
        &self,
        base_url: Option<&str>,
        auth: &ResolvedAuth,
    ) -> Result<&ConsoleCatalog, AgentError> {
        let url = console_models_url(base_url);
        self.console
            .get_or_try_init(|| async {
                let body = self.transport.get_text(auth, &url).await?;
                serde_json::from_str(&body).map_err(|error| AgentError::Config {
                    message: format!("failed to parse OpenCode Console models: {error}"),
                })
            })
            .await
    }

    async fn lookup_console(
        &self,
        catalog: &'static CatalogData,
        zen: &'static ProviderData,
        sub_provider: &str,
        actual_id: &str,
        session_id: Option<&SessionRef>,
    ) -> Result<(CatalogMeta, EndpointType, ResolvedAuth), AgentError> {
        if self.auth.is_some() {
            return Err(AgentError::Config {
                message: format!(
                    "OpenCode Console models are only available on the built-in {ZEN_SLUG} provider"
                ),
            });
        }
        let auth = match self.catalog_auth(catalog, zen).await? {
            CatalogAuth::Keyed(auth) => auth,
            CatalogAuth::FreeOnly(_) | CatalogAuth::Gated(_) => {
                return Err(AgentError::Config {
                    message: format!(
                        "OpenCode Console model '{sub_provider}/{actual_id}' requires an API key; run `maki auth login {ZEN_SLUG}`"
                    ),
                });
            }
        };
        let console = self.console_models(zen.base_url.as_deref(), &auth).await?;
        let model = console
            .get(sub_provider)
            .and_then(|provider| provider.models.get(actual_id))
            .ok_or_else(|| AgentError::Config {
                message: format!(
                    "model '{sub_provider}/{actual_id}' not found in the OpenCode Console catalog"
                ),
            })?;
        let (api_format, base_url) = model.route().ok_or_else(|| AgentError::Config {
            message: format!("model '{sub_provider}/{actual_id}' has no API route maki can use"),
        })?;
        let auth = auth.with_base_url(Some(base_url.to_owned()));
        let auth = zen.request_auth(auth, session_id)?;
        Ok((model.meta(), api_format, auth))
    }

    async fn do_list_models(&self) -> Result<Vec<ModelInfo>, AgentError> {
        let catalog = shared_catalog().await;
        let Some(data) = catalog.provider(ZEN_SLUG) else {
            return if blocking(|| zen_has_key(&catalog.state_dir)).await {
                Err(AgentError::Config {
                    message: CATALOG_UNAVAILABLE.into(),
                })
            } else {
                Ok(Vec::new())
            };
        };
        let free_models_enabled = data.free_models_enabled();
        let mut models =
            blocking(move || data.available_models(&catalog.state_dir, free_models_enabled)).await;
        if self.auth.is_none()
            && let Ok(CatalogAuth::Keyed(auth)) = self.catalog_auth(catalog, data).await
        {
            let console = self.console_models(data.base_url.as_deref(), &auth);
            match timeout(CONSOLE_LISTING_WAIT, console).await {
                Ok(Ok(console)) => models.extend(console_models_info(console)),
                Ok(Err(error)) => debug!(
                    provider = ZEN_SLUG,
                    %error,
                    "failed to list OpenCode Console models, using the catalog's"
                ),
                Err(_) => debug!(
                    provider = ZEN_SLUG,
                    "the OpenCode Console did not answer in time, using the catalog's models"
                ),
            }
        }
        models.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(models)
    }

    async fn lookup(
        &self,
        sub_provider: &str,
        actual_id: &str,
        session_id: Option<&SessionRef>,
    ) -> Result<(CatalogMeta, EndpointType, ResolvedAuth), AgentError> {
        let catalog = shared_catalog().await;
        match catalog.lookup(sub_provider, actual_id) {
            Ok((meta, provider_data)) => {
                let auth = self.catalog_auth(catalog, provider_data).await?;
                let auth = auth.unlocked(sub_provider)?.clone();
                let auth = provider_data.request_auth(auth, session_id)?;
                Ok((meta.clone(), provider_data.api_format, auth))
            }
            Err(_) if sub_provider.starts_with(CONSOLE_PROVIDER_PREFIX) => {
                let zen = catalog
                    .provider(ZEN_SLUG)
                    .ok_or_else(|| AgentError::Config {
                        message: CATALOG_UNAVAILABLE.into(),
                    })?;
                self.lookup_console(catalog, zen, sub_provider, actual_id, session_id)
                    .await
            }
            Err(error) => Err(error),
        }
    }
}

/// Zen is listed for everyone, so a missing catalog only deserves a warning
/// for someone who configured a key. Without one there is nothing to list and
/// nothing to fix.
fn zen_has_key(state_dir: &StateDir) -> bool {
    std::env::var(ENV_VAR).is_ok() || load_provider_credentials(state_dir, ZEN_SLUG).is_some()
}

impl Provider for Opencode {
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
            let (sub_provider, actual_id) =
                model.id.split_once('/').unwrap_or((ZEN_SLUG, &model.id));

            let (meta, api_format, auth) = self.lookup(sub_provider, actual_id, session_id).await?;

            let mut buf = String::new();
            let system = with_prefix(&self.system_prefix, system, &mut buf);

            self.transport
                .stream(
                    api_format,
                    &meta.stream_model(model, actual_id),
                    messages,
                    system,
                    tools,
                    event_tx,
                    &auth,
                    &opts,
                )
                .await
        })
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
        Box::pin(self.do_list_models())
    }
}

/// An OpenCode failure that re-authenticating cannot clear.
pub(crate) struct NonLoginError {
    pub(crate) message: String,
    /// Plan quota, so also not worth a retry or a key rotation.
    pub(crate) is_quota: bool,
}

/// OpenCode wraps billing and plan failures in `{"error":{"type","message"}}`
/// and serves them on the same statuses as a genuinely expired token, so the
/// shared error type has to ask us before it tells the user to log in again.
pub(crate) fn non_login_error(status: u16, body: &str) -> Option<NonLoginError> {
    if !matches!(status, 401 | 429) {
        return None;
    }
    let body: Value = serde_json::from_str(body).ok()?;
    let error_type = body.pointer("/error/type")?.as_str()?;
    let is_quota = QUOTA_ERROR_TYPES.contains(&error_type);
    if !is_quota && !NON_LOGIN_ERROR_TYPES.contains(&error_type) {
        return None;
    }
    let fallback = if is_quota {
        QUOTA_FALLBACK_MESSAGE
    } else {
        NON_LOGIN_FALLBACK_MESSAGE
    };
    Some(NonLoginError {
        message: body
            .pointer("/error/message")
            .and_then(Value::as_str)
            .filter(|message| !message.trim().is_empty())
            .unwrap_or(fallback)
            .to_owned(),
        is_quota,
    })
}

const ROLLING_LABEL: &str = "5-hour";
const WEEKLY_LABEL: &str = "Weekly";
const MONTHLY_LABEL: &str = "Monthly";
const RATE_LIMITED_STATUS: &str = "rate-limited";
const RATE_LIMITED_DETAIL: &str = "rate limited";

#[derive(Default, Deserialize)]
struct GoUsageResponse {
    usage: GoUsage,
}

#[derive(Default, Deserialize)]
struct GoUsage {
    #[serde(default)]
    rolling: Option<GoWindow>,
    #[serde(default)]
    weekly: Option<GoWindow>,
    #[serde(default)]
    monthly: Option<GoWindow>,
}

#[derive(Deserialize)]
struct GoWindow {
    percent: Option<f64>,
    #[serde(
        default,
        rename = "resetsAt",
        deserialize_with = "crate::types::deserialize_reset_at"
    )]
    resets_at: Option<u64>,
    status: Option<String>,
}

impl GoUsage {
    fn limits(self) -> Vec<UsageLimit> {
        [
            (ROLLING_LABEL, self.rolling),
            (WEEKLY_LABEL, self.weekly),
            (MONTHLY_LABEL, self.monthly),
        ]
        .into_iter()
        .filter_map(|(label, window)| window.map(|window| (label, window)))
        .map(|(label, window)| UsageLimit {
            label: label.to_owned(),
            percentage: window
                .percent
                .map(|percent| percent.round().clamp(0.0, 100.0) as u32),
            reset_at: window.resets_at,
            detail: (window.status.as_deref() == Some(RATE_LIMITED_STATUS))
                .then(|| RATE_LIMITED_DETAIL.to_owned()),
        })
        .collect()
    }
}

/// The shape `UsageEndpoint::url` answers, see the wire sample in the tests.
fn parse_usage(body: &str) -> Result<ProviderUsage, AgentError> {
    let response: GoUsageResponse = serde_json::from_str(body)?;
    Ok(ProviderUsage {
        plan: None,
        limits: response.usage.limits(),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::net::{Ipv4Addr, TcpListener};

    use maki_config::providers::{ProviderDef, ProvidersConfig};
    use maki_storage::auth::{ProviderCredentials, save_provider_credentials};
    use test_case::test_case;
    use tokio::time::Instant;

    use super::*;
    use crate::providers::catalog::schema::{CatalogCost, CatalogModel, CatalogProvider};
    use crate::providers::catalog::seed_catalog_for_tests;
    use crate::test_support::{Canned, isolated_home, serve};

    const SAVED_KEY: &str = "sk-zen-saved";
    const PLUGIN_KEY: &str = "sk-plugin";
    const PAID_MODEL: &str = "paid-model";
    const PAID_PRICE: f64 = 1.0;
    const UNSET_KEY_ENV: &str = "MAKI_TEST_UNSET_ZEN_KEY";
    const CHAT_NPM: &str = "@ai-sdk/openai-compatible";
    const AUTHORIZATION_HEADER: &str = "authorization";
    const SAVED_AUTHORIZATION: &str = "Bearer sk-zen-saved";
    const CONFIG_HEADER: &str = "x-gateway";
    const UNSET_HEADER_VALUE: &str = "${MAKI_TEST_UNSET_ZEN_KEY}";
    const CONSOLE_PATH: &str = "/console/api/v1/models";
    const CONSOLE_MODEL_ID: &str = "console-deepseek/deepseek-flash";
    const CONSOLE_ROUTE: &str = "https://opencode.ai/inference/custom/conn_test";
    const CONSOLE_EMPTY_SCRIPT: &[Canned] = &[Canned::at(CONSOLE_PATH, Canned::json(200, "{}"))];
    const CONSOLE_FAILING_SCRIPT: &[Canned] = &[Canned::at(CONSOLE_PATH, Canned::json(500, "{}"))];
    const CONSOLE_LIST_SCRIPT: &[Canned] =
        &[Canned::at(CONSOLE_PATH, Canned::json(200, CONSOLE_BODY))];
    const CONSOLE_BODY: &str = r#"{
        "opencode": {"models": {"ignored-catalog-model": {"type": "chat"}}},
        "console-deepseek": {
            "models": {
                "deepseek-flash": {
                    "type": "chat",
                    "limit": {"context": 1048576, "output": 393216},
                    "modalities": {"input": ["text", "image/jpeg"], "output": ["text"]},
                    "capabilities": {"reasoning": {"supported": true}},
                    "cost": {"text": {
                        "input": {"price": 0.15, "cache": {"read": 0.003}},
                        "output": {"price": 0.6}
                    }},
                    "api": {"chat-completions": {"base_url": "https://opencode.ai/inference/custom/conn_test"}}
                },
                "embedding-only": {
                    "type": "embedding",
                    "api": {"chat-completions": {"base_url": "https://opencode.ai/inference/custom/conn_test"}}
                },
                "responses-only": {
                    "type": "chat",
                    "api": {"responses": {"base_url": "https://opencode.ai/inference/custom/conn_test"}}
                },
                "foreign-host": {
                    "type": "chat",
                    "api": {"chat-completions": {"base_url": "https://api.deepseek.com/v1"}}
                }
            }
        }
    }"#;

    fn paid_model() -> CatalogModel {
        CatalogModel {
            cost: Some(CatalogCost {
                input: Some(PAID_PRICE),
                output: Some(PAID_PRICE),
                cache_read: None,
                cache_write: None,
            }),
            ..CatalogModel::default()
        }
    }

    fn save_saved_key() {
        let state_dir = StateDir::resolve().unwrap();
        let creds = ProviderCredentials {
            api_key: SAVED_KEY.into(),
            host: None,
        };
        save_provider_credentials(&state_dir, ZEN_SLUG, &creds).unwrap();
    }

    fn seed_zen_catalog(api: String, models: HashMap<String, CatalogModel>) {
        let state_dir = StateDir::resolve().unwrap();
        let zen = CatalogProvider {
            name: ZEN_DISPLAY_NAME.into(),
            env: vec![UNSET_KEY_ENV.into()],
            npm: CHAT_NPM.into(),
            api: Some(api),
            models,
        };
        seed_catalog_for_tests(HashMap::from([(ZEN_SLUG.into(), zen)]), state_dir);
    }

    const SAMPLE_BODY: &str = r#"{"usage":{
        "rolling": {"status":"active","percent":62,"resetsAt":"2026-11-03T19:30:00Z"},
        "weekly": {"status":"rate-limited","percent":31.4,"resetsAt":"2026-11-08T00:00:00Z"},
        "monthly": {"status":"active","percent":0,"resetsAt":"2026-12-01T00:00:00Z"}
    }}"#;

    fn usage(body: &str) -> Vec<UsageLimit> {
        parse_usage(body).unwrap().limits
    }

    #[test]
    fn parse_usage_windows_keep_order_percent_and_reset() {
        let limits = usage(SAMPLE_BODY);
        assert_eq!(limits.len(), 3);
        assert_eq!(limits[0].label, ROLLING_LABEL);
        assert_eq!(limits[0].percentage, Some(62));
        assert_eq!(limits[0].detail, None);
        assert_eq!(limits[1].percentage, Some(31));
        assert_eq!(limits[1].detail.as_deref(), Some(RATE_LIMITED_DETAIL));
        assert_eq!(limits[2].percentage, Some(0));
        assert!(limits.iter().all(|limit| limit.reset_at.is_some()));
    }

    #[test]
    fn parse_usage_missing_windows_are_skipped() {
        let limited: GoUsageResponse =
            serde_json::from_str(r#"{"usage":{"weekly":{"percent":5}}}"#).unwrap();
        assert_eq!(limited.usage.limits()[0].label, WEEKLY_LABEL);
    }

    #[test]
    fn parse_usage_unknown_status_is_dropped() {
        let limits = usage(r#"{"usage":{"rolling":{"status":"what-now","percent":1}}}"#);
        assert_eq!(limits[0].detail, None);
    }

    #[test_case(false, &[PAID_MODEL], Some(SAVED_AUTHORIZATION) ; "saved_key_lists_and_sends_paid_models")]
    #[test_case(true,  &[],           None                      ; "broken_config_headers_hide_the_models")]
    #[tokio::test]
    async fn zen_request_auth(
        broken_headers: bool,
        expected_models: &[&str],
        expected_authorization: Option<&str>,
    ) {
        let _home = isolated_home();
        if broken_headers {
            let mut config = ProvidersConfig::default();
            let def = ProviderDef {
                headers: BTreeMap::from([(CONFIG_HEADER.into(), UNSET_HEADER_VALUE.into())]),
                ..ProviderDef::default()
            };
            config.upsert(ZEN_SLUG.into(), def);
            config.save().unwrap();
        }
        let (base_url, _requests) = serve(CONSOLE_EMPTY_SCRIPT);
        save_saved_key();
        seed_zen_catalog(base_url, HashMap::from([(PAID_MODEL.into(), paid_model())]));

        let opencode = Opencode::new(Timeouts::default());
        let listed: Vec<String> = opencode
            .list_models()
            .await
            .unwrap()
            .into_iter()
            .map(|model| model.id)
            .collect();
        assert_eq!(listed, expected_models);
        let auth = opencode.lookup(ZEN_SLUG, PAID_MODEL, None).await.ok();
        let sent = auth
            .as_ref()
            .and_then(|(_, _, auth)| auth.header(AUTHORIZATION_HEADER));
        assert_eq!(sent, expected_authorization);
    }

    #[tokio::test]
    async fn lists_console_byok_models_and_skips_unsupported() {
        let _home = isolated_home();
        let (base_url, requests) = serve(CONSOLE_LIST_SCRIPT);
        save_saved_key();
        seed_zen_catalog(base_url, HashMap::from([(PAID_MODEL.into(), paid_model())]));

        let opencode = Opencode::new(Timeouts::default());
        let models = opencode.list_models().await.unwrap();
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, [CONSOLE_MODEL_ID, PAID_MODEL]);
        let console = models
            .iter()
            .find(|model| model.id == CONSOLE_MODEL_ID)
            .unwrap();
        assert_eq!(console.context_window, Some(1_048_576));
        assert_eq!(console.max_output_tokens, Some(393_216));
        assert_eq!(console.supports_thinking, Some(true));
        assert_eq!(console.supports_vision, Some(true));
        assert_eq!(console.pricing.as_ref().unwrap().input, 0.15);
        let request = &requests.lock().unwrap()[0];
        assert_eq!(request.path, CONSOLE_PATH);
        assert_eq!(request.authorization(), SAVED_AUTHORIZATION);
    }

    #[tokio::test]
    async fn plugin_auth_never_queries_console() {
        let _home = isolated_home();
        let (base_url, console_requests) = serve(CONSOLE_LIST_SCRIPT);
        save_saved_key();
        seed_zen_catalog(
            base_url.clone(),
            HashMap::from([(PAID_MODEL.into(), paid_model())]),
        );
        let auth = ResolvedAuth::bearer(ZEN_SLUG, PLUGIN_KEY)
            .unwrap()
            .with_base_url(Some(base_url));
        let opencode = Opencode::with_auth(Arc::new(Mutex::new(auth)), Timeouts::default());

        let ids: Vec<String> = opencode
            .list_models()
            .await
            .unwrap()
            .into_iter()
            .map(|model| model.id)
            .collect();
        assert_eq!(ids, [PAID_MODEL]);

        let model = Model::from_spec(&format!("{ZEN_SLUG}/{CONSOLE_MODEL_ID}")).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let result = opencode
            .stream_message(
                &model,
                &[],
                "",
                &Value::Array(Vec::new()),
                &tx,
                RequestOptions::default(),
                None,
            )
            .await;
        assert!(matches!(result, Err(AgentError::Config { .. })));
        assert!(console_requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn console_listing_failure_keeps_catalog_models() {
        let _home = isolated_home();
        let (base_url, _requests) = serve(CONSOLE_FAILING_SCRIPT);
        save_saved_key();
        seed_zen_catalog(base_url, HashMap::from([(PAID_MODEL.into(), paid_model())]));

        let opencode = Opencode::new(Timeouts::default());
        let ids: Vec<String> = opencode
            .list_models()
            .await
            .unwrap()
            .into_iter()
            .map(|model| model.id)
            .collect();
        assert_eq!(ids, [PAID_MODEL]);
    }

    /// The clock is paused, so the wait costs no time.
    #[tokio::test(start_paused = true)]
    async fn a_console_that_never_answers_keeps_catalog_models() {
        let _home = isolated_home();
        let silent = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let base_url = format!("http://{}", silent.local_addr().unwrap());
        save_saved_key();
        seed_zen_catalog(base_url, HashMap::from([(PAID_MODEL.into(), paid_model())]));

        let started = Instant::now();
        let models = Opencode::new(Timeouts::default())
            .list_models()
            .await
            .unwrap();

        let ids: Vec<String> = models.into_iter().map(|model| model.id).collect();
        assert_eq!(ids, [PAID_MODEL]);
        assert!(started.elapsed() < CONSOLE_LISTING_WAIT * 2);
    }

    #[tokio::test]
    async fn console_byok_model_resolves_to_its_console_route() {
        let _home = isolated_home();
        let (base_url, _requests) = serve(CONSOLE_LIST_SCRIPT);
        save_saved_key();
        seed_zen_catalog(base_url, HashMap::new());

        let (sub_provider, model_id) = CONSOLE_MODEL_ID.split_once('/').unwrap();
        let (_, api_format, auth) = Opencode::new(Timeouts::default())
            .lookup(sub_provider, model_id, None)
            .await
            .unwrap();
        assert_eq!(api_format, EndpointType::ChatCompletions);
        assert_eq!(auth.base_url.as_deref(), Some(CONSOLE_ROUTE));
        assert_eq!(auth.header(AUTHORIZATION_HEADER), Some(SAVED_AUTHORIZATION));
    }

    #[test_case(CONSOLE_ROUTE, true ; "opencode_host")]
    #[test_case("https://eu.opencode.ai/inference", true ; "real_subdomain")]
    #[test_case("http://opencode.ai/inference", false ; "plain_http")]
    #[test_case("https://evilopencode.ai/inference", false ; "suffix_without_a_dot")]
    #[test_case("https://opencode.ai.evil.test/inference", false ; "host_as_a_prefix")]
    #[test_case("https://opencode.ai@evil.test/inference", false ; "host_as_userinfo")]
    #[test_case("", false ; "empty")]
    fn key_only_goes_to_opencode_over_https(base_url: &str, expected: bool) {
        assert_eq!(may_receive_key(base_url), expected);
    }
}
