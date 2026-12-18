//! Models.dev catalog: fetching, caching, and provider dispatch.
//!
//! The catalog is fetched from `models.dev/api.json` and cached locally. Each
//! provider in the catalog becomes a [`ProviderData`], and models are looked up
//! at stream time via [`CatalogData::lookup`].
//!
//! Per-slug providers (e.g. a user who configures `nvidia/...` directly) get
//! their own [`CatalogProvider`] instance, created from the same
//! [`ProviderData`].

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use maki_config::ThinkingDisplay;
use maki_config::providers::ProvidersConfig;
use reqwest::Client;
use reqwest::header::HeaderMap;
use serde_json::Value;
use tokio::sync::OnceCell;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};

use maki_storage::StateDir;
use maki_storage::auth::load_provider_credentials;
use maki_storage::id::SessionRef;

use crate::headers::HeaderError;
use crate::model::{Model, ModelInfo, ModelPricing};
use crate::provider::{BoxFuture, Provider};
use crate::providers::anthropic::{self, shared};
use crate::providers::codec::SessionCarrier;
use crate::providers::openai_compat::{
    DEFAULT_MAX_TOKENS_FIELD, MODELS_PATH, OpenAiCompatConfig, OpenAiCompatProvider,
};
use crate::providers::{
    ResolvedAuth, Timeouts, http_client, ok_sse, opencode, plugin, status_and_text,
};
use crate::spec::ProviderRegistry;
use crate::{
    AgentError, EffortDialect, Message, ProviderEvent, ProviderUsage, RequestOptions,
    StreamResponse, ThinkingConfig, dialect,
};

const MESSAGES_PATH: &str = "/messages";

/// models.dev ids for a subscription route to a provider we ship, keyed to its
/// slug. The plan prepaid every model, so its zero rates are never read, and it
/// is never served on its own. Its limits and modalities still describe a model
/// the route serves first (glm-5.4 launched on the coding plan alone), until
/// the provider's own entry lists it.
const PLAN_CATALOG_IDS: &[(&str, &str)] = &[("zai-coding-plan", "zai")];

/// models.dev ids for providers we ship a client for under another name, so
/// their metadata lands under the slug a model spec is written with.
const BUILTIN_CATALOG_IDS: &[(&str, &str)] =
    &[("github-copilot", "copilot"), ("regolo-ai", "regolo")];

/// Builtins with no native client of their own, so a spec row knowing them
/// must not drop them from the catalog.
pub(crate) const CATALOG_BACKED_BUILTINS: &[&str] = opencode::SLUGS;

/// How the chat completions wire spells effort.
const CHAT_DIALECT: EffortDialect<'static> = dialect::PREFER_HIGH;

/// Provider modules own their entry here; the catalog only reads it.
const QUIRKS: &[(&[&str], ProviderQuirks)] = &[
    (&[opencode::ZEN_SLUG], opencode::ZEN_QUIRKS),
    (&[opencode::GO_SLUG], opencode::GO_QUIRKS),
];

const CATALOG_URL: &str = "https://models.dev/api.json";
const CATALOG_CACHE_FILE: &str = "models-dev-catalog.json";
const CATALOG_CACHE_TTL: Duration = Duration::from_secs(86400);

pub(crate) const ALLOWED_NPM: &[&str] = &["@ai-sdk/openai-compatible", "@ai-sdk/anthropic"];

const IMAGE_MODALITY: &str = "image";
const IMAGE_MODALITY_PREFIX: &str = "image/";

/// Used only where the catalog is the whole story. A builtin has its spec
/// fallbacks to reach for instead, which are per provider and so beat a guess.
const DEFAULT_CONTEXT: u32 = 128_000;
const DEFAULT_OUTPUT: u32 = 64_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointType {
    ChatCompletions,
    Messages,
}

/// Behaviour a provider needs beyond what models.dev publishes.
#[derive(Debug, Clone, Default)]
pub struct ProviderQuirks {
    pub free_tier: Option<FreeTier>,
    /// Headers only: the catalog transport builds bodies no quirk reaches.
    pub session_id: SessionCarrier,
    /// Quota endpoint a [`CatalogProvider::fetch_usage`] reads, with the
    /// parser that understands the wire it answers.
    pub usage: Option<UsageEndpoint>,
    /// Whether `/models` answers what the account can use, which then prunes
    /// the catalog's global list. The catalog still supplies the metadata.
    pub lists_models: bool,
}

/// One provider's quota endpoint. `parse` sits beside `url` so the generic
/// fetch never has to know a wire shape that belongs to the provider module.
/// No `PartialEq`: comparing fn pointers is not meaningful equality.
#[derive(Debug, Clone, Copy)]
pub struct UsageEndpoint {
    pub url: &'static str,
    pub parse: fn(&str) -> Result<ProviderUsage, AgentError>,
}

/// A no-key tier that unlocks only zero-priced models, and only after the
/// user opts in via `providers.<config_slug>.enable_free_models`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FreeTier {
    pub public_key: &'static str,
    pub config_slug: &'static str,
}

impl FreeTier {
    /// Read live so an edit takes effect without a restart, and read leniently
    /// because this runs per request: `load()` exits the process on a parse
    /// error, which is fine at startup and fatal in the middle of a turn.
    fn opted_in(&self) -> bool {
        ProvidersConfig::load_or_default()
            .get(self.config_slug)
            .and_then(|def| def.enable_free_models)
            .unwrap_or(false)
    }
}

fn quirks_for(slug: &str) -> ProviderQuirks {
    QUIRKS
        .iter()
        .find(|(slugs, _)| slugs.contains(&slug))
        .map(|(_, quirks)| quirks.clone())
        .unwrap_or_default()
}

/// Provider metadata from the catalog, exposed for the login UI.
#[derive(Clone, Debug)]
pub struct ProviderData {
    pub slug: String,
    pub display_name: String,
    /// Environment variable names for API keys
    pub env_keys: Vec<String>,
    /// API base URL
    pub base_url: Option<String>,
    /// NPM package name. Used to determine how to interact with the model.
    pub npm: String,
    /// API format (ChatCompletions or Messages)
    pub api_format: EndpointType,
    /// Models for this provider
    pub models: HashMap<String, CatalogMeta>,
    pub quirks: ProviderQuirks,
}

/// An unpriced entry counts as free, the same reading `enable_free_models` has
/// always had. Only catalog providers reach this, and a free tier is the one
/// place models.dev is reliably explicit about a zero.
fn is_free_model(meta: &CatalogMeta) -> bool {
    meta.pricing
        .as_ref()
        .is_none_or(|pricing| pricing.input == 0.0 && pricing.output == 0.0)
}

impl ProviderData {
    pub(crate) fn new(
        slug: String,
        catalog_provider: &schema::CatalogProvider,
        api_format: EndpointType,
        models: HashMap<String, CatalogMeta>,
    ) -> Self {
        Self {
            quirks: quirks_for(&slug),
            slug,
            display_name: catalog_provider.name.clone(),
            env_keys: catalog_provider.env.clone(),
            base_url: catalog_provider.api.clone(),
            npm: catalog_provider.npm.clone(),
            api_format,
            models,
        }
    }

    pub fn load_key_from_storage(&self, state_dir: &StateDir) -> Option<String> {
        let creds = load_provider_credentials(state_dir, &self.slug)?;
        Some(creds.api_key)
    }

    pub fn resolve_api_key(&self, state_dir: &StateDir) -> Option<String> {
        for var in &self.env_keys {
            if let Ok(val) = std::env::var(var) {
                debug!(provider = %self.display_name, var = %var, "api key resolved from env");
                return Some(val);
            }
        }
        if let Some(key) = self.load_key_from_storage(state_dir) {
            debug!(provider = %self.display_name, "api key resolved from storage");
            return Some(key);
        }
        None
    }

    pub fn env_key_set(&self) -> Option<&str> {
        self.env_keys
            .iter()
            .find(|e| std::env::var(e).is_ok())
            .map(|s| s.as_str())
    }

    /// Reads the config fresh so an edit takes effect without a restart.
    pub(crate) fn free_models_enabled(&self) -> bool {
        self.quirks.free_tier.is_some_and(|tier| tier.opted_in())
    }

    pub(crate) fn request_auth(
        &self,
        mut auth: ResolvedAuth,
        session_id: Option<&SessionRef>,
    ) -> Result<ResolvedAuth, HeaderError> {
        if let Some(session) = session_id {
            self.quirks.session_id.apply_headers(session, &mut auth)?;
        }
        Ok(auth)
    }

    fn auth_headers(&self, api_key: &str) -> Vec<(String, String)> {
        match self.npm.as_str() {
            "@ai-sdk/anthropic" => vec![("x-api-key".into(), api_key.into())],
            _ => vec![("authorization".into(), format!("Bearer {api_key}"))],
        }
    }

    fn auth_for(&self, api_key: &str) -> Result<ResolvedAuth, AgentError> {
        Ok(ResolvedAuth::new(&self.slug, self.auth_headers(api_key))?
            .with_base_url(self.base_url.clone()))
    }

    pub fn build_auth(&self, state_dir: &StateDir) -> Result<Authentication, AgentError> {
        if let Some(key) = self.resolve_api_key(state_dir) {
            return Ok(Authentication::KeyBased(self.auth_for(&key)?));
        }
        match self.quirks.free_tier {
            Some(tier) => Ok(Authentication::FreeKey(
                self.auth_for(tier.public_key)?,
                tier,
            )),
            None => Ok(Authentication::NoAuth),
        }
    }

    /// Whether [`CatalogProvider::new`] would build, asked without building
    /// it and its clients. A free tier counts opted in or not: the opt-in
    /// only picks [`CatalogAuth::FreeOnly`] over [`CatalogAuth::Gated`].
    pub(crate) fn catalog_available(&self, state_dir: &StateDir) -> bool {
        matches!(
            self.build_auth(state_dir),
            Ok(Authentication::KeyBased(_) | Authentication::FreeKey(..))
        )
    }

    pub(crate) fn catalog_auth(
        &self,
        state_dir: &StateDir,
        allow_free_fallback: bool,
    ) -> Result<CatalogAuth, AgentError> {
        Ok(match self.build_auth(state_dir)? {
            Authentication::KeyBased(auth) => CatalogAuth::Keyed(auth),
            Authentication::FreeKey(auth, _) if allow_free_fallback => CatalogAuth::FreeOnly(auth),
            Authentication::FreeKey(_, tier) => CatalogAuth::Gated(tier),
            Authentication::NoAuth => {
                let slug = &self.slug;
                return Err(config_error(format!(
                    "no API key configured for provider '{slug}'; run `maki auth login {slug}`"
                )));
            }
        })
    }

    pub fn available_models(
        &self,
        state_dir: &StateDir,
        enable_free_models: bool,
    ) -> Vec<ModelInfo> {
        // A broken `[<slug>.headers]` hides the models instead of killing the
        // whole listing; creating the provider reports the real error.
        let Ok(auth) = self.build_auth(state_dir) else {
            return Vec::new();
        };
        let unlocks = Unlocks::from_authentication(&auth);
        let mut models: Vec<ModelInfo> = self
            .models
            .iter()
            .filter(|(_, meta)| self.lists_model(meta, unlocks, enable_free_models))
            .map(|(model_id, meta)| meta.model_info(model_id))
            .collect();
        models.sort_by(|a, b| a.id.cmp(&b.id));
        models
    }

    /// The one listing rule both wires read: a provider with a free tier treats
    /// zero-priced rows as opt-in, a freemium catalog shows them either way,
    /// and the public key unlocks only the free ones.
    fn lists_model(&self, meta: &CatalogMeta, unlocks: Unlocks, enable_free_models: bool) -> bool {
        let free = is_free_model(meta);
        let shows_free = self.quirks.free_tier.is_none() || enable_free_models;
        (shows_free || !free)
            && match unlocks {
                Unlocks::All => true,
                Unlocks::FreeOnly => free,
                Unlocks::Nothing => false,
            }
    }
}

/// What a resolved credential lets a listing show, so both wires spell the auth
/// rule once.
#[derive(Clone, Copy)]
enum Unlocks {
    All,
    FreeOnly,
    Nothing,
}

impl Unlocks {
    fn from_authentication(auth: &Authentication) -> Self {
        match auth {
            Authentication::KeyBased(_) => Self::All,
            Authentication::FreeKey(..) => Self::FreeOnly,
            Authentication::NoAuth => Self::Nothing,
        }
    }

    fn from_catalog_auth(auth: &CatalogAuth) -> Self {
        match auth {
            CatalogAuth::Keyed(_) => Self::All,
            CatalogAuth::FreeOnly(_) => Self::FreeOnly,
            CatalogAuth::Gated(_) => Self::Nothing,
        }
    }
}

/// What models.dev publishes about one model. Every field is `Option` because
/// "the catalog says no" and "the catalog does not say" have to stay apart: a
/// builtin has a spec and a curated table to fall through to, and collapsing
/// the two here would let a thin upstream row shrink a 1M window to 128k, or
/// turn thinking off for a model we know reasons.
#[derive(Clone, Debug, Default)]
pub struct CatalogMeta {
    pub context: Option<u32>,
    pub output: Option<u32>,
    pub pricing: Option<ModelPricing>,
    pub supports_thinking: Option<bool>,
    pub supports_vision: Option<bool>,
}

impl CatalogMeta {
    pub(crate) fn context_window(&self) -> u32 {
        self.context.unwrap_or(DEFAULT_CONTEXT)
    }

    pub(crate) fn max_output(&self) -> u32 {
        self.output.unwrap_or(DEFAULT_OUTPUT)
    }

    pub(crate) fn model_info(&self, model_id: &str) -> ModelInfo {
        ModelInfo {
            id: model_id.to_string(),
            context_window: Some(self.context_window()),
            max_output_tokens: Some(self.max_output()),
            pricing: Some(self.pricing.clone().unwrap_or_default()),
            supports_thinking: self.supports_thinking,
            supports_vision: self.supports_vision,
            tier: None,
            provider_info: None,
            extra: None,
            effort: None,
        }
    }
}

#[derive(Clone)]
pub enum Authentication {
    /// User has a configured API key — all models accessible
    KeyBased(ResolvedAuth),
    /// The provider's public token; unlocks zero-priced models only
    FreeKey(ResolvedAuth, FreeTier),
    /// No authentication available
    NoAuth,
}

pub(crate) struct CatalogData {
    providers: HashMap<String, ProviderData>,
    /// Kept aside for providers that ship a built-in client, since listing them
    /// in `providers` would show them twice in the login pickers. The catalog is
    /// still the only source that keeps up with what they release, so a model
    /// missing from our static tables can read its rates and limits here.
    builtin_models: HashMap<String, HashMap<String, CatalogMeta>>,
    /// [`PLAN_CATALOG_IDS`] rows under their provider's slug, rates dropped.
    /// Read only for a model the provider's own entry misses.
    plan_models: HashMap<String, HashMap<String, CatalogMeta>>,
    pub(crate) state_dir: StateDir,
}

impl CatalogData {
    fn empty(state_dir: StateDir) -> Self {
        Self {
            providers: HashMap::new(),
            builtin_models: HashMap::new(),
            plan_models: HashMap::new(),
            state_dir,
        }
    }

    fn from_index(index: schema::CatalogIndex, state_dir: &StateDir) -> Self {
        let mut providers = HashMap::new();
        let mut builtin_models = HashMap::new();
        let mut plan_models = HashMap::new();

        for (provider_id, provider) in index {
            if let Some(slug) = plan_slug(&provider_id) {
                let models = parse_models(&provider.models)
                    .into_iter()
                    .map(|(id, meta)| {
                        (
                            id,
                            CatalogMeta {
                                pricing: None,
                                ..meta
                            },
                        )
                    })
                    .collect();
                plan_models.insert(slug.to_string(), models);
                continue;
            }
            let slug = builtin_slug(&provider_id);
            // maki brings its own client for these, so the catalog only lends
            // metadata, like the limits that keep requests inside the context.
            // A bundled plugin counts even while turned off, so the catalog
            // never serves it in its place.
            if ProviderRegistry::is_shipped(slug) && !CATALOG_BACKED_BUILTINS.contains(&slug) {
                let models = parse_models(&provider.models);
                debug!(
                    provider = %provider_id,
                    slug,
                    models = models.len(),
                    "built-in provider: keeping catalog metadata only"
                );
                builtin_models.insert(slug.to_string(), models);
                continue;
            }

            if !is_servable(&provider_id, &provider.npm, provider.api.is_some()) {
                continue;
            }

            let models = parse_models(&provider.models);
            let model_count = models.len();
            let api_format = determine_catalog_format(&provider.npm);
            let provider_data =
                ProviderData::new(provider_id.clone(), &provider, api_format, models);
            providers.insert(provider_id.clone(), provider_data);

            debug!(
                provider = %provider_id,
                models = model_count,
                format = %provider.npm,
                "catalog provider registered",
            );
        }

        Self {
            providers,
            builtin_models,
            plan_models,
            state_dir: state_dir.clone(),
        }
    }

    pub(crate) fn provider(&self, slug: &str) -> Option<&ProviderData> {
        self.providers.get(slug)
    }

    fn model_meta(&self, slug: &str, model_id: &str) -> Option<&CatalogMeta> {
        self.providers
            .get(slug)
            .and_then(|data| data.models.get(model_id))
            .or_else(|| self.builtin_models.get(slug)?.get(model_id))
            .or_else(|| self.plan_models.get(slug)?.get(model_id))
    }

    pub(crate) fn lookup(
        &self,
        provider: &str,
        model_id: &str,
    ) -> Result<(&CatalogMeta, &ProviderData), AgentError> {
        let provider_data = self
            .providers
            .get(provider)
            .ok_or_else(|| config_error(format!("provider '{provider}' not found in catalog")))?;
        let meta = provider_data.models.get(model_id).ok_or_else(|| {
            config_error(format!(
                "model '{provider}/{model_id}' not found in catalog"
            ))
        })?;
        Ok((meta, provider_data))
    }

    /// A plugin owns its slug, so a catalog entry of the same name would be a
    /// second provider under it.
    pub(crate) fn all_providers(&self) -> Vec<&ProviderData> {
        let mut providers: Vec<&ProviderData> = self
            .providers
            .values()
            .filter(|p| !plugin::is_registered(&p.slug))
            .collect();
        providers.sort_by_key(|p| p.display_name.to_lowercase());
        providers
    }
}

pub(crate) fn config_error(message: String) -> AgentError {
    AgentError::Config { message }
}

static CATALOG_PROVIDER_CONFIG: OpenAiCompatConfig = OpenAiCompatConfig {
    slug: Cow::Borrowed(""),
    api_key_env: Cow::Borrowed(""),
    base_url: Cow::Borrowed(""),
    max_tokens_field: Cow::Borrowed(DEFAULT_MAX_TOKENS_FIELD),
    include_stream_usage: true,
    usage_cost: false,
    provider_name: Cow::Borrowed("catalog"),
};

static SHARED_CATALOG: OnceCell<CatalogData> = OnceCell::const_new();

/// The catalog, loaded from the on-disk cache and fetched once if the cache
/// is cold or stale. Concurrent first callers share the one fetch.
pub(crate) async fn shared_catalog() -> &'static CatalogData {
    SHARED_CATALOG.get_or_init(init_catalog).await
}

/// Loads the models.dev catalog, fetching once if the cache is cold or stale.
/// Waits for the fetch, so only startup paths call it; every other lookup
/// stays on the `*_if_available` variants.
pub async fn warm_catalog() {
    shared_catalog().await;
}

/// Force-refetches the models.dev catalog; failures keep the stale catalog and cache.
/// Waits for the fetch, so only `maki models --refresh` calls it. Returns false
/// when plugin load already warmed (or is warming) this process's catalog,
/// which then keeps that copy while the next run reads the new cache.
pub async fn refresh_catalog() -> Result<bool, AgentError> {
    let state_dir = StateDir::resolve()
        .map_err(|e| config_error(format!("failed to resolve state dir: {e}")))?;
    let data = fetch_catalog(&state_dir).await?;
    Ok(SHARED_CATALOG.set(data).is_ok())
}

/// Returns the list of all providers in alphabetical order.
pub async fn catalog_providers() -> Vec<&'static ProviderData> {
    shared_catalog().await.all_providers()
}

/// Returns the list of catalog providers only if the catalog has already been downloaded.
/// Does NOT trigger downloading.
pub fn catalog_providers_if_available() -> Option<Vec<&'static ProviderData>> {
    SHARED_CATALOG.get().map(CatalogData::all_providers)
}

/// Returns the ProviderData for a specific catalog provider, if found.
pub async fn catalog_provider(provider_id: &str) -> Option<&'static ProviderData> {
    shared_catalog().await.provider(provider_id)
}

/// Non-blocking variant of [`catalog_provider`]: returns the `ProviderData` only
/// if the catalog has already been downloaded. Never triggers a fetch.
pub fn catalog_provider_if_available(provider_id: &str) -> Option<&'static ProviderData> {
    SHARED_CATALOG.get()?.provider(provider_id)
}

/// What a catalog provider's wire sends for `choice`. The messages wire
/// spells thinking its own way, and a cold catalog leaves it as it is.
pub(crate) fn sends_if_available(slug: &str, choice: ThinkingConfig) -> ThinkingConfig {
    catalog_provider_if_available(slug)
        .map(|data| match data.api_format {
            EndpointType::ChatCompletions => CHAT_DIALECT.sends(choice),
            EndpointType::Messages => choice,
        })
        .unwrap_or(choice)
}

/// The env var each catalog provider reads its key from, if one is set. A cold
/// catalog gives nothing, because a fetch here would stall every spawn.
pub(crate) fn key_vars_if_available() -> Vec<String> {
    SHARED_CATALOG
        .get()
        .into_iter()
        .flat_map(|catalog| catalog.providers.values())
        .filter_map(ProviderData::env_key_set)
        .map(str::to_owned)
        .collect()
}

/// Non-blocking availability check for catalog-backed providers: true only when
/// the catalog is already warm, contains the slug, and auth resolves (API key or
/// free access). Never triggers a fetch, unlike [`try_create`].
pub fn available_if_warm(slug: &str) -> bool {
    let Some(data) = catalog_provider_if_available(slug) else {
        return false;
    };
    let Ok(state_dir) = StateDir::resolve() else {
        return false;
    };
    data.catalog_available(&state_dir)
}

/// Whether maki serves `slug` from models.dev, which makes any key saved for
/// it that provider's. Reads the warm catalog, else the disk cache at any age,
/// and never fetches: a catalog maki never cached is one it never offered a
/// login for.
pub(crate) fn serves_slug(slug: &str) -> bool {
    if let Some(catalog) = SHARED_CATALOG.get() {
        return catalog.providers.contains_key(slug);
    }
    let Some(text) = catalog_cache_path().and_then(|path| fs::read_to_string(path).ok()) else {
        return false;
    };
    serde_json::from_str::<HashMap<String, schema::ProviderHead>>(&text)
        .ok()
        .and_then(|mut heads| heads.remove(slug))
        .is_some_and(|head| is_servable(slug, &head.npm, head.api.is_some()))
}

fn catalog_cache_path() -> Option<PathBuf> {
    let dir = maki_storage::paths::cache_dir().ok()?;
    Some(dir.join(CATALOG_CACHE_FILE))
}

async fn load_cached_catalog() -> Option<schema::CatalogIndex> {
    let path = catalog_cache_path()?;
    let meta = tokio::fs::metadata(&path).await.ok()?;

    let modified = meta.modified().ok()?;
    let age = SystemTime::now().duration_since(modified).ok()?;
    if age > CATALOG_CACHE_TTL {
        debug!("catalog cache expired");
        return None;
    }

    let text = tokio::fs::read_to_string(&path).await.ok()?;
    let index: schema::CatalogIndex = serde_json::from_str(&text).ok()?;
    debug!("loaded catalog from cache");
    Some(index)
}

async fn save_cached_catalog(index: &schema::CatalogIndex) {
    let path = match catalog_cache_path() {
        Some(p) => p,
        None => return,
    };
    if let Some(dir) = path.parent() {
        let _ = tokio::fs::create_dir_all(dir).await;
    }
    let text = match serde_json::to_string_pretty(index) {
        Ok(t) => t,
        Err(e) => {
            warn!(error = %e, "failed to serialize catalog for cache");
            return;
        }
    };
    if let Err(e) = tokio::fs::write(&path, &text).await {
        warn!(error = %e, path = %path.display(), "failed to write catalog cache");
    } else {
        debug!(path = %path.display(), "cached catalog");
    }
}

async fn fetch_remote_catalog_async(client: &Client) -> Result<schema::CatalogIndex, AgentError> {
    let request = client.get(CATALOG_URL).build()?;

    let (status, text) = status_and_text(client, request).await.map_err(|e| {
        warn!(error = %e, CATALOG_URL, "failed to fetch catalog");
        config_error(format!("failed to fetch catalog from {CATALOG_URL}: {e}"))
    })?;

    if status != 200 {
        return Err(AgentError::api(
            status,
            format!("catalog fetch returned HTTP {status}"),
        ));
    }

    serde_json::from_str(&text)
        .map_err(|e| config_error(format!("failed to parse catalog JSON: {e}")))
}

fn determine_catalog_format(npm: &str) -> EndpointType {
    match npm {
        "@ai-sdk/anthropic" => EndpointType::Messages,
        _ => EndpointType::ChatCompletions,
    }
}

fn plan_slug(catalog_id: &str) -> Option<&'static str> {
    PLAN_CATALOG_IDS
        .iter()
        .find(|(id, _)| *id == catalog_id)
        .map(|(_, slug)| *slug)
}

fn builtin_slug(catalog_id: &str) -> &str {
    BUILTIN_CATALOG_IDS
        .iter()
        .find(|(id, _)| *id == catalog_id)
        .map_or(catalog_id, |(_, slug)| slug)
}

/// Whether we could stream from this provider ourselves: one of the two
/// protocols we speak, at a base URL the catalog publishes. Shipped providers
/// never get here, they bring their own client and only need the metadata.
fn is_servable(provider_id: &str, npm: &str, has_api: bool) -> bool {
    if !ALLOWED_NPM.contains(&npm) {
        debug!(provider = %provider_id, npm, "skipping provider: unsupported npm package");
        return false;
    }
    if plan_slug(provider_id).is_some() {
        debug!(provider = %provider_id, "skipping provider: prepaid plan route");
        return false;
    }
    if !has_api {
        debug!(provider = %provider_id, "skipping provider: no API URL in catalog");
        return false;
    }
    true
}

fn parse_models(models: &HashMap<String, schema::CatalogModel>) -> HashMap<String, CatalogMeta> {
    models
        .iter()
        .map(|(model_id, model)| (model_id.clone(), parse_model(model)))
        .collect()
}

/// A published `0` is "nobody filled this in", never a real cap. Around a sixth
/// of models.dev carries one, mostly image, audio and embedding rows, and a few
/// chat models on aggregator providers. Letting it through sends
/// `"max_tokens": 0` on the wire and leaves a context window of zero, which
/// reads as an overflow on every turn, so it is dropped here at the boundary
/// and the usual fallbacks answer instead.
pub(crate) fn published_limit(limit: Option<u32>) -> Option<u32> {
    limit.filter(|tokens| *tokens > 0)
}

pub(crate) fn has_image_modality(modalities: &[String]) -> bool {
    modalities
        .iter()
        .any(|modality| modality == IMAGE_MODALITY || modality.starts_with(IMAGE_MODALITY_PREFIX))
}

fn parse_model(model: &schema::CatalogModel) -> CatalogMeta {
    let limit = model.limit.as_ref();
    // A published `modalities` answers the vision question on its own; only a
    // row that lists none falls back to the coarser `attachment` flag.
    let supports_vision = match model.modalities.as_ref() {
        Some(modalities) => Some(has_image_modality(&modalities.input)),
        None => model.attachment,
    };
    CatalogMeta {
        context: published_limit(limit.and_then(|l| l.context)),
        output: published_limit(limit.and_then(|l| l.output)),
        pricing: model.cost.as_ref().map(|cost| {
            ModelPricing::per_million(
                cost.input.unwrap_or(0.0),
                cost.output.unwrap_or(0.0),
                cost.cache_write.unwrap_or(0.0),
                cost.cache_read.unwrap_or(0.0),
            )
        }),
        supports_thinking: model.reasoning,
        supports_vision,
    }
}

async fn fetch_catalog(state_dir: &StateDir) -> Result<CatalogData, AgentError> {
    let index = fetch_remote_catalog_async(&http_client(Timeouts::default())).await?;
    save_cached_catalog(&index).await;
    Ok(CatalogData::from_index(index, state_dir))
}

// Try cache first, then fetch from remote.
async fn init_catalog() -> CatalogData {
    let state_dir = match StateDir::resolve() {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, "failed to resolve state dir");
            return CatalogData::empty(StateDir::from_path("".into()));
        }
    };

    if let Some(index) = load_cached_catalog().await {
        return CatalogData::from_index(index, &state_dir);
    }

    match fetch_catalog(&state_dir).await {
        Ok(data) => data,
        Err(e) => {
            warn!(error = %e, "catalog fetch failed, using empty catalog");
            CatalogData::empty(state_dir)
        }
    }
}

/// Wire layer shared by `CatalogProvider` and `Opencode`, so a header fix
/// lands once.
pub(crate) struct CatalogTransport {
    chat_compat: OpenAiCompatProvider,
}

impl CatalogTransport {
    pub(crate) fn new(timeouts: Timeouts) -> Self {
        Self {
            chat_compat: OpenAiCompatProvider::new(&CATALOG_PROVIDER_CONFIG, timeouts),
        }
    }

    pub(crate) async fn get_text(
        &self,
        auth: &ResolvedAuth,
        url: &str,
    ) -> Result<String, AgentError> {
        self.chat_compat.get_text(auth, url).await
    }

    /// The ids the provider says it serves. Only the ids: the catalog stays the
    /// source of pricing, limits and capabilities.
    async fn list_model_ids(&self, auth: &ResolvedAuth) -> Result<Vec<String>, AgentError> {
        let models = self
            .chat_compat
            .fetch_and_parse_models(auth, MODELS_PATH, |row| {
                row["id"]
                    .as_str()
                    .map(|id| ModelInfo::id_only(id.to_owned()))
            })
            .await?;
        Ok(models.into_iter().map(|model| model.id).collect())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn stream(
        &self,
        api_format: EndpointType,
        model: &Model,
        messages: &[Message],
        system: &str,
        tools: &Value,
        event_tx: &UnboundedSender<ProviderEvent>,
        auth: &ResolvedAuth,
        opts: &RequestOptions,
    ) -> Result<StreamResponse, AgentError> {
        match api_format {
            EndpointType::ChatCompletions => {
                let mut body = self.chat_compat.build_body(
                    model,
                    messages,
                    system,
                    tools,
                    opts.thinking,
                    auth.top_p,
                );
                opts.thinking
                    .apply_reasoning_effort(&mut body, &CHAT_DIALECT, model);
                self.chat_compat
                    .do_stream(model, &HeaderMap::new(), &body, event_tx, auth)
                    .await
            }
            EndpointType::Messages => {
                let system_blocks = vec![shared::SystemBlock {
                    r#type: "text",
                    text: system,
                    cache_control: Some(shared::EPHEMERAL),
                }];
                let mut body = shared::build_request_body_with_system(
                    model,
                    messages,
                    &system_blocks,
                    tools,
                    opts.thinking,
                    ThinkingDisplay::Summarized,
                    auth.top_p,
                );
                body["model"] = serde_json::json!(model.id);
                body["stream"] = serde_json::json!(true);
                let client = self.chat_compat.client();
                let request = auth.finish(
                    client
                        .post(format!(
                            "{}{}",
                            auth.base_url.as_deref().unwrap_or(""),
                            MESSAGES_PATH
                        ))
                        .header("content-type", "application/json")
                        .header("anthropic-version", anthropic::API_VERSION)
                        .body(serde_json::to_vec(&body)?),
                )?;
                debug!(model = %model.id, "sending Anthropic-format request via catalog");
                ok_sse(client, request, self.chat_compat.stream_timeout(), |body| {
                    anthropic::parse_sse(body, event_tx, ThinkingDisplay::Summarized)
                })
                .await
            }
        }
    }
}

/// `Provider` for a single catalog sub-provider. Created with a resolved
/// `ProviderData` (from `maki_providers::catalog_provider(slug)`) plus the
/// auth that the models.dev catalog would have used for that sub-provider.
pub struct CatalogProvider {
    data: &'static ProviderData,
    auth: CatalogAuth,
    /// Read once so a listing and the auth it resolved against agree.
    free_models_enabled: bool,
    transport: CatalogTransport,
}

/// Which models the resolved auth unlocks: a real key unlocks every row the
/// free-model policy allows, the no-key `enable_free_models` opt-in unlocks
/// free models only, and `Gated` unlocks nothing. `Gated` holds no credentials
/// at all, so it can never send the public token by accident: discovery lists
/// nothing, and only an actual attempt to stream tells the user to log in or
/// opt in.
pub(crate) enum CatalogAuth {
    Keyed(ResolvedAuth),
    FreeOnly(ResolvedAuth),
    Gated(FreeTier),
}

impl CatalogAuth {
    pub(crate) fn unlocked(&self, slug: &str) -> Result<&ResolvedAuth, AgentError> {
        match self {
            Self::Keyed(auth) | Self::FreeOnly(auth) => Ok(auth),
            Self::Gated(tier) => Err(config_error(format!(
                "provider '{slug}' has no API key; run `maki auth login {slug}` or set providers.{}.enable_free_models = true to use its free models",
                tier.config_slug
            ))),
        }
    }
}

impl CatalogProvider {
    pub fn new(
        data: &'static ProviderData,
        state_dir: &StateDir,
        timeouts: Timeouts,
        free_models_enabled: bool,
    ) -> Result<Self, AgentError> {
        Ok(Self {
            auth: data.catalog_auth(state_dir, free_models_enabled)?,
            free_models_enabled,
            data,
            transport: CatalogTransport::new(timeouts),
        })
    }

    /// The ids the provider says it serves, or `None` when the catalog's own
    /// list stands: the provider has no `/models` of its own, or the probe
    /// failed or answered nothing, and a stale catalog beats an empty picker.
    async fn served_ids(&self) -> Option<HashSet<String>> {
        let (CatalogAuth::Keyed(auth) | CatalogAuth::FreeOnly(auth)) = &self.auth else {
            return None;
        };
        let provider = &self.data.slug;
        match self.transport.list_model_ids(auth).await {
            Ok(ids) if !ids.is_empty() => Some(ids.into_iter().collect()),
            Ok(_) => {
                warn!(
                    provider,
                    "model listing answered nothing, using the catalog's"
                );
                None
            }
            Err(e) => {
                warn!(
                    provider,
                    error = %e,
                    "model listing failed, using the catalog's"
                );
                None
            }
        }
    }
}

impl Provider for CatalogProvider {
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
            let auth = self.auth.unlocked(&self.data.slug)?.clone();
            let auth = self.data.request_auth(auth, session_id)?;
            let meta = self
                .data
                .models
                .get(&model.id)
                .ok_or_else(|| AgentError::Config {
                    message: format!(
                        "model '{}' not found from provider '{}'",
                        model.id, self.data.slug
                    ),
                })?;
            let stream_model = Model {
                id: model.id.clone(),
                // The turn budget the agent set rides along in `..model`, and
                // [`Model::output_tokens`] clamps it to this cap on read, so
                // reporting what the endpoint accepts is all this has to do.
                max_output_tokens: Some(meta.max_output()),
                context_window: meta.context_window(),
                ..model.clone()
            };
            self.transport
                .stream(
                    self.data.api_format,
                    &stream_model,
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
        Box::pin(async move {
            let served = match self.data.quirks.lists_models {
                true => self.served_ids().await,
                false => None,
            };
            let unlocks = Unlocks::from_catalog_auth(&self.auth);
            Ok(self
                .data
                .models
                .iter()
                .filter(|(model_id, _)| served.as_ref().is_none_or(|ids| ids.contains(*model_id)))
                .filter(|(_, meta)| {
                    self.data
                        .lists_model(meta, unlocks, self.free_models_enabled)
                })
                .map(|(model_id, meta)| meta.model_info(model_id))
                .collect())
        })
    }

    fn fetch_usage(&self) -> BoxFuture<'_, Result<Option<ProviderUsage>, AgentError>> {
        Box::pin(async move {
            let Some(endpoint) = self.data.quirks.usage else {
                return Ok(None);
            };
            if matches!(self.auth, CatalogAuth::FreeOnly(_)) {
                return Ok(None);
            }
            let auth = self.auth.unlocked(&self.data.slug)?;
            let body = self
                .transport
                .chat_compat
                .get_text(auth, endpoint.url)
                .await?;
            (endpoint.parse)(&body).map(Some)
        })
    }
}

#[cfg(test)]
pub(crate) fn seed_catalog_for_tests(index: schema::CatalogIndex, state_dir: StateDir) {
    let _ = SHARED_CATALOG.set(CatalogData::from_index(index, &state_dir));
}

#[cfg(test)]
pub(crate) fn warm_empty_catalog_for_tests(state_dir: StateDir) {
    seed_catalog_for_tests(HashMap::new(), state_dir);
}

/// Defers catalog resolution to first use so that provider construction
/// never blocks on a cold-cache models.dev fetch (which would freeze the UI
/// event loop or stall model discovery). Resolution errors, including an
/// unknown slug, surface on the first request instead.
struct LazyCatalogProvider {
    slug: String,
    timeouts: Timeouts,
    inner: OnceCell<Result<CatalogProvider, String>>,
}

impl LazyCatalogProvider {
    async fn resolve(&self) -> Result<&CatalogProvider, AgentError> {
        let created = self
            .inner
            .get_or_init(|| async {
                create_resolved(&self.slug, self.timeouts)
                    .await
                    .map_err(|e| e.to_string())
            })
            .await;
        match created {
            Ok(provider) => Ok(provider),
            Err(message) => Err(AgentError::Config {
                message: message.clone(),
            }),
        }
    }
}
impl Provider for LazyCatalogProvider {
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
            self.resolve()
                .await?
                .stream_message(model, messages, system, tools, event_tx, opts, session_id)
                .await
        })
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
        Box::pin(async move { self.resolve().await?.list_models().await })
    }

    fn fetch_usage(&self) -> BoxFuture<'_, Result<Option<ProviderUsage>, AgentError>> {
        Box::pin(async move { self.resolve().await?.fetch_usage().await })
    }
}

async fn create_resolved(slug: &str, timeouts: Timeouts) -> Result<CatalogProvider, AgentError> {
    let data = catalog_provider(slug)
        .await
        .ok_or_else(|| AgentError::Config {
            message: format!("unknown provider '{slug}'"),
        })?;
    let state_dir = StateDir::resolve().map_err(|e| AgentError::Config {
        message: format!("failed to resolve state dir: {e}"),
    })?;
    let allow_free_fallback = data.free_models_enabled();
    CatalogProvider::new(data, &state_dir, timeouts, allow_free_fallback)
}

/// Try to create a `CatalogProvider` for the given slug. Returns `None` if
/// the catalog is warm and the slug is not in it. With a cold catalog it
/// returns a [`LazyCatalogProvider`] instead of blocking on the fetch;
/// membership is then checked on first use.
pub fn try_create(slug: &str, timeouts: Timeouts) -> Option<Result<Box<dyn Provider>, AgentError>> {
    if let Some(catalog) = SHARED_CATALOG.get() {
        let data = catalog.provider(slug)?;
        let state_dir = StateDir::resolve().ok()?;
        let allow_free_fallback = data.free_models_enabled();
        return Some(
            CatalogProvider::new(data, &state_dir, timeouts, allow_free_fallback)
                .map(|c| Box::new(c) as Box<dyn Provider>),
        );
    }
    Some(Ok(Box::new(LazyCatalogProvider {
        slug: slug.to_string(),
        timeouts,
        inner: OnceCell::new(),
    })))
}

/// Look up a single model's metadata in the models.dev catalog, only if the
/// catalog has already been downloaded. Never triggers a fetch, so callers
/// (e.g. `Model::from_spec`) must tolerate `None` and fall through, since
/// the catalog may still be warming in the background.
pub(crate) fn model_meta_if_available(slug: &str, model_id: &str) -> Option<CatalogMeta> {
    SHARED_CATALOG.get()?.model_meta(slug, model_id).cloned()
}

/// True when the model belongs to a provider with a [`FreeTier`] and is free
/// by the same [`is_free_model`] definition gating `enable_free_models` (zero
/// input and output price). Never triggers a fetch.
pub(crate) fn free_model_if_available(slug: &str, model_id: &str) -> bool {
    catalog_provider_if_available(slug).is_some_and(|data| {
        data.quirks.free_tier.is_some() && data.models.get(model_id).is_some_and(is_free_model)
    })
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use tokio::sync::mpsc::unbounded_channel;

    use tokio::sync::OnceCell;

    use super::schema::{CatalogCost, CatalogIndex, CatalogLimits, CatalogModel, CatalogProvider};
    use std::sync::Arc;

    use super::{
        Authentication, CatalogData, CatalogMeta, CatalogTransport, EndpointType, ProviderData,
        ProviderQuirks, SessionRef, StateDir, available_if_warm, determine_catalog_format,
        parse_model, quirks_for,
    };
    use crate::model::{FactSources, Model, ModelEntry, ModelInfo, ModelPricing};
    use crate::provider::Provider;
    use crate::providers::{ResolvedAuth, Timeouts, opencode};
    use crate::spec::ProviderRegistry;
    use crate::test_support::{Canned, serve};
    use crate::{AgentError, Effort, ModelFamily, ModelTier, RequestOptions};
    use test_case::test_case;

    const SESSION_HEADER: &str = "x-opencode-session";
    const OPT_IN_HINT: &str = "providers.opencode.enable_free_models = true";
    /// A builtin with a static model table, so it is never a catalog provider.
    const BUILTIN_SLUG: &str = "xai";
    const BUILTIN_BASE_URL: &str = "https://api.x.ai/v1";
    /// Stands in for a model released after our tables were written, so no
    /// curated row of any provider starts with it.
    const UNLISTED_MODEL: &str = "v9-turbo";
    /// A release that starts with a curated id without being it, the shape
    /// `lookup_entry` cannot tell apart from the row it belongs to.
    const SIBLING_SUFFIX: &str = "-preview";
    /// Same shape, but the catalog row publishes nothing beyond a price.
    const QUIET_SIBLING_SUFFIX: &str = "-quiet";
    /// A release the curated row does cover, only date-stamped.
    const SNAPSHOT_SUFFIX: &str = "-20260401";
    const UNLISTED_INPUT_PRICE: f64 = 1.5;
    const UNLISTED_OUTPUT_PRICE: f64 = 4.5;
    const UNLISTED_CACHE_READ: f64 = 0.15;
    const UNLISTED_CONTEXT: u32 = 512_000;
    const UNLISTED_OUTPUT: u32 = 96_000;
    /// Nothing like any real rate, so whichever source a model read is obvious.
    const STALE_CATALOG_PRICE: f64 = 99.0;
    const ZAI_PLAN_ID: &str = "zai-coding-plan";
    const ZAI_SLUG: &str = "zai";
    const PAID_INPUT_PRICE: f64 = 1.0;
    const PAID_CONTEXT: u32 = 128_000;
    const PAID_OUTPUT: u32 = 64_000;
    /// Stands in for `OPENCODE_API_KEY`, which a dev running the tests may
    /// well have set, and then the free fallback would never kick in.
    const UNSET_KEY_ENV: &str = "MAKI_TEST_UNSET_KEY";
    const CHAT_NPM: &str = "@ai-sdk/openai-compatible";
    const MESSAGES_NPM: &str = "@ai-sdk/anthropic";
    const CATALOG_API_URL: &str = "https://catalog.example/v1";
    const LISTED_MODEL: &str = "listed";
    const REJECTED: &[Canned] = &[Canned::json(401, r#"{"error":{"message":"no"}}"#)];
    const SERVED_PATH: &str = "/v1/models";
    const SERVED_BODY: &str =
        r#"{"object":"list","data":[{"id":"paid-model"},{"id":"free-model"}]}"#;
    const SERVED_SCRIPT: &[Canned] = &[Canned::json(200, SERVED_BODY)];
    const FAILING_SCRIPT: &[Canned] = &[Canned::json(500, "{}")];
    const EMPTY_SCRIPT: &[Canned] = &[Canned::json(200, r#"{"object":"list","data":[]}"#)];

    #[test]
    fn new_rejects_no_auth() {
        let (_tmp, state_dir) = temp_state_dir();
        let data = Box::leak(Box::new(ProviderData {
            slug: "test".into(),
            display_name: "Test".into(),
            env_keys: vec![],
            base_url: None,
            npm: "@ai-sdk/openai".into(),
            api_format: EndpointType::ChatCompletions,
            models: HashMap::new(),
            quirks: ProviderQuirks::default(),
        }));
        let result = super::CatalogProvider::new(data, &state_dir, Timeouts::default(), true);
        assert!(matches!(result, Err(AgentError::Config { .. })));
    }

    #[test_case("opencode",    true,  true  ; "zen_with_session")]
    #[test_case("opencode-go", true,  true  ; "go_with_session")]
    #[test_case("opencode-go", false, false ; "go_without_session")]
    #[test_case("anthropic",   true,  false ; "other_provider_never")]
    fn request_auth_sets_opencode_session_header(slug: &str, with_session: bool, expected: bool) {
        let data = ProviderData {
            slug: slug.into(),
            quirks: quirks_for(slug),
            ..opencode_go_provider_data("UNUSED")
        };
        let session = SessionRef::generate();
        let auth = data
            .request_auth(
                ResolvedAuth::for_test(None, Vec::new()),
                with_session.then_some(&session),
            )
            .unwrap();
        assert_eq!(
            auth.header(SESSION_HEADER),
            expected.then(|| session.as_str())
        );
    }

    /// Limits are published so nothing under test reads a default; only the
    /// price separates the two rows.
    fn priced(input: f64) -> CatalogMeta {
        CatalogMeta {
            context: Some(PAID_CONTEXT),
            output: Some(PAID_OUTPUT),
            pricing: Some(ModelPricing {
                input,
                output: input * 2.0,
                ..ModelPricing::default()
            }),
            supports_thinking: Some(false),
            supports_vision: Some(false),
        }
    }

    fn opencode_go_provider_data(env_key: &str) -> ProviderData {
        ProviderData {
            quirks: opencode::GO_QUIRKS,
            slug: "opencode-go".into(),
            display_name: "Opencode Go".into(),
            env_keys: vec![env_key.into()],
            base_url: Some("https://opencode.ai/zen/go/v1".into()),
            npm: "@ai-sdk/openai-compatible".into(),
            api_format: EndpointType::ChatCompletions,
            models: HashMap::from([
                ("paid-model".into(), priced(PAID_INPUT_PRICE)),
                ("free-model".into(), priced(0.0)),
            ]),
        }
    }

    fn leaked_go_provider_data(env_key: &str) -> &'static ProviderData {
        Box::leak(Box::new(opencode_go_provider_data(env_key)))
    }

    async fn listed_ids(provider: &super::CatalogProvider) -> Vec<String> {
        let mut ids: Vec<String> = provider
            .list_models()
            .await
            .unwrap()
            .into_iter()
            .map(|model| model.id)
            .collect();
        ids.sort();
        ids
    }

    /// The catalog path without a `/models` probe, so the test cannot reach
    /// the real endpoint.
    fn catalog_only(data: &'static ProviderData) -> &'static ProviderData {
        let mut data = data.clone();
        data.quirks.lists_models = false;
        Box::leak(Box::new(data))
    }

    /// A Go provider with one catalog row the endpoint does not serve.
    fn served_go_provider_data(env_key: &str, base_url: String) -> &'static ProviderData {
        let mut data = opencode_go_provider_data(env_key);
        data.base_url = Some(base_url);
        data.models
            .insert("retired-model".into(), priced(PAID_INPUT_PRICE));
        Box::leak(Box::new(data))
    }

    /// The free tier authenticates with the public key, which the quota
    /// endpoint answers with a 401. There is no quota to show, so it is
    /// `Ok(None)`, while a missing key stays an error.
    #[tokio::test]
    async fn free_only_auth_has_no_usage() {
        let (_tmp, state_dir) = temp_state_dir();
        let data = leaked_go_provider_data("MAKI_TEST_OPENCODE_GO_UNSET_KEY_30518");
        let provider =
            super::CatalogProvider::new(data, &state_dir, Timeouts::default(), true).unwrap();
        assert!(matches!(provider.auth, super::CatalogAuth::FreeOnly(_)));
        assert!(provider.fetch_usage().await.unwrap().is_none());
    }

    /// The wrapper receives `/usage` calls before the catalog has warmed, and
    /// the trait default would answer `Ok(None)` for a provider that does have
    /// an endpoint. Gated auth fails inside `fetch_usage`, so the error, not
    /// `Ok(None)`, is the proof the call was forwarded.
    #[tokio::test]
    async fn lazy_provider_forwards_fetch_usage_to_resolution() {
        let (_tmp, state_dir) = temp_state_dir();
        let data = leaked_go_provider_data("MAKI_TEST_OPENCODE_GO_UNSET_KEY_87016");
        let resolved =
            super::CatalogProvider::new(data, &state_dir, Timeouts::default(), false).unwrap();
        let lazy = super::LazyCatalogProvider {
            slug: "opencode-go".into(),
            timeouts: Timeouts::default(),
            inner: OnceCell::from(Ok(resolved)),
        };
        let error = lazy.fetch_usage().await.unwrap_err();
        assert!(error.to_string().contains("no API key"), "{error}");
    }

    #[tokio::test]
    async fn gated_free_fallback_hides_models_and_refuses_streaming() {
        let (_tmp, state_dir) = temp_state_dir();
        let data = leaked_go_provider_data("MAKI_TEST_OPENCODE_GO_UNSET_KEY_52814");
        let provider =
            super::CatalogProvider::new(data, &state_dir, Timeouts::default(), false).unwrap();
        assert!(provider.list_models().await.unwrap().is_empty());

        let model = Model {
            id: "free-model".into(),
            provider: Arc::from("opencode-go"),
            tier: ModelTier::Medium,
            family: ModelFamily::Generic,
            supports_tool_examples_override: None,
            thinking_override: None,
            supports_vision_override: None,
            supports_fast_override: None,
            pricing: ModelPricing::default(),
            subsidised_by: None,
            discovered_free: false,
            max_output_tokens: None,
            turn_output_tokens: None,
            sources: FactSources::default(),
            context_window: 0,
            thinking_fields: None,
        };
        let (tx, _rx) = unbounded_channel();
        let result = provider
            .stream_message(
                &model,
                &[],
                "",
                &serde_json::json!([]),
                &tx,
                RequestOptions::default(),
                None,
            )
            .await;
        assert!(matches!(
            result,
            Err(AgentError::Config { message }) if message.contains(OPT_IN_HINT)
        ));
    }

    #[test_case(EndpointType::ChatCompletions, "/v1/chat/completions" ; "chat_completions")]
    #[test_case(EndpointType::Messages, "/v1/messages" ; "messages")]
    #[tokio::test]
    async fn transport_sends_each_wire_to_its_path(api_format: EndpointType, expected: &str) {
        let (_tmp, state_dir) = temp_state_dir();
        super::warm_empty_catalog_for_tests(state_dir);
        let (base_url, requests) = serve(REJECTED);
        let auth = ResolvedAuth::new(opencode::GO_SLUG, Vec::new())
            .unwrap()
            .with_base_url(Some(base_url));
        let model = Model::from_spec(&format!("{}/{LISTED_MODEL}", opencode::GO_SLUG)).unwrap();
        let (tx, _rx) = unbounded_channel();
        let _ = CatalogTransport::new(Timeouts::default())
            .stream(
                api_format,
                &model,
                &[],
                "",
                &serde_json::json!([]),
                &tx,
                &auth,
                &RequestOptions::default(),
            )
            .await;

        assert_eq!(requests.lock().unwrap()[0].path, expected);
    }

    #[tokio::test]
    async fn catalog_provider_list_models_free_fallback_hides_paid_models() {
        let (_tmp, state_dir) = temp_state_dir();
        let data = catalog_only(leaked_go_provider_data(
            "MAKI_TEST_OPENCODE_GO_UNSET_KEY_91472",
        ));
        let provider =
            super::CatalogProvider::new(data, &state_dir, Timeouts::default(), true).unwrap();
        let models = provider.list_models().await.unwrap();
        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["free-model"]);
    }

    #[tokio::test]
    async fn catalog_provider_hides_free_models_without_opt_in() {
        let (_tmp, state_dir) = temp_state_dir();
        unsafe { std::env::set_var("MAKI_TEST_OPENCODE_GO_KEY_41827", "real-key") };
        let data = catalog_only(leaked_go_provider_data("MAKI_TEST_OPENCODE_GO_KEY_41827"));
        let provider =
            super::CatalogProvider::new(data, &state_dir, Timeouts::default(), false).unwrap();
        assert_eq!(listed_ids(&provider).await, ["paid-model"]);

        let provider =
            super::CatalogProvider::new(data, &state_dir, Timeouts::default(), true).unwrap();
        assert_eq!(listed_ids(&provider).await, ["free-model", "paid-model"]);
        unsafe { std::env::remove_var("MAKI_TEST_OPENCODE_GO_KEY_41827") };
    }

    /// A freemium catalog (openrouter) has no free tier to opt in to, so its
    /// zero-priced rows always show.
    #[tokio::test]
    async fn catalog_provider_keeps_free_models_without_a_free_tier() {
        let (_tmp, state_dir) = temp_state_dir();
        unsafe { std::env::set_var("MAKI_TEST_FREEMIUM_KEY_20163", "real-key") };
        let data = Box::leak(Box::new(ProviderData {
            slug: "freemium".into(),
            quirks: ProviderQuirks::default(),
            ..opencode_go_provider_data("MAKI_TEST_FREEMIUM_KEY_20163")
        }));
        let provider =
            super::CatalogProvider::new(data, &state_dir, Timeouts::default(), false).unwrap();
        assert_eq!(listed_ids(&provider).await, ["free-model", "paid-model"]);
        unsafe { std::env::remove_var("MAKI_TEST_FREEMIUM_KEY_20163") };
    }

    /// The endpoint decides which catalog rows exist: models.dev keeps listing
    /// models the gateway has retired.
    #[tokio::test]
    async fn listing_drops_catalog_models_the_endpoint_does_not_serve() {
        let (base_url, requests) = serve(SERVED_SCRIPT);
        let (_tmp, state_dir) = temp_state_dir();
        unsafe { std::env::set_var("MAKI_TEST_OPENCODE_GO_LIST_36281", "real-key") };
        let data = served_go_provider_data("MAKI_TEST_OPENCODE_GO_LIST_36281", base_url);
        let provider =
            super::CatalogProvider::new(data, &state_dir, Timeouts::default(), false).unwrap();
        assert_eq!(listed_ids(&provider).await, ["paid-model"]);
        assert_eq!(requests.lock().unwrap()[0].path, SERVED_PATH);
        unsafe { std::env::remove_var("MAKI_TEST_OPENCODE_GO_LIST_36281") };
    }

    /// A failed probe falls back to the catalog rather than emptying the picker.
    #[tokio::test]
    async fn listing_keeps_the_catalog_when_the_endpoint_fails() {
        let (base_url, _requests) = serve(FAILING_SCRIPT);
        let (_tmp, state_dir) = temp_state_dir();
        unsafe { std::env::set_var("MAKI_TEST_OPENCODE_GO_FAIL_58104", "real-key") };
        let data = served_go_provider_data("MAKI_TEST_OPENCODE_GO_FAIL_58104", base_url);
        let provider =
            super::CatalogProvider::new(data, &state_dir, Timeouts::default(), false).unwrap();
        assert_eq!(listed_ids(&provider).await, ["paid-model", "retired-model"]);
        unsafe { std::env::remove_var("MAKI_TEST_OPENCODE_GO_FAIL_58104") };
    }

    /// A 200 with no models is a broken probe, not an account with nothing:
    /// pruning the catalog on it would empty the picker.
    #[tokio::test]
    async fn listing_keeps_the_catalog_when_the_endpoint_answers_nothing() {
        let (base_url, _requests) = serve(EMPTY_SCRIPT);
        let (_tmp, state_dir) = temp_state_dir();
        unsafe { std::env::set_var("MAKI_TEST_OPENCODE_GO_EMPTY_70152", "real-key") };
        let data = served_go_provider_data("MAKI_TEST_OPENCODE_GO_EMPTY_70152", base_url);
        let provider =
            super::CatalogProvider::new(data, &state_dir, Timeouts::default(), false).unwrap();
        assert_eq!(listed_ids(&provider).await, ["paid-model", "retired-model"]);
        unsafe { std::env::remove_var("MAKI_TEST_OPENCODE_GO_EMPTY_70152") };
    }

    fn temp_state_dir() -> (tempfile::TempDir, StateDir) {
        let tmp = tempfile::tempdir().unwrap();
        let state_dir = StateDir::from_path(tmp.path().to_path_buf());
        (tmp, state_dir)
    }

    #[test]
    fn catalog_format_messages_for_anthropic() {
        assert_eq!(
            determine_catalog_format("@ai-sdk/anthropic"),
            EndpointType::Messages
        );
    }

    #[test]
    fn catalog_format_chat_for_openai_compat() {
        assert_eq!(
            determine_catalog_format("@ai-sdk/openai-compatible"),
            EndpointType::ChatCompletions
        );
    }

    #[test]
    fn catalog_provider_roundtrip_json() {
        let provider = CatalogProvider {
            name: "Test Provider".into(),
            env: vec!["TEST_API_KEY".into()],
            npm: "@ai-sdk/openai-compatible".into(),
            api: Some("https://test.api/v1".into()),
            models: HashMap::from([(
                "test-model".into(),
                CatalogModel {
                    limit: Some(CatalogLimits {
                        context: Some(128_000),
                        input: None,
                        output: Some(64_000),
                    }),
                    cost: Some(CatalogCost {
                        input: Some(0.5),
                        output: Some(1.5),
                        cache_read: Some(0.1),
                        cache_write: Some(0.2),
                    }),
                    provider: None,
                    ..Default::default()
                },
            )]),
        };

        let json = serde_json::to_string_pretty(&provider).unwrap();
        let deserialized: CatalogProvider = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.name, "Test Provider");
        assert_eq!(deserialized.npm, "@ai-sdk/openai-compatible");
        assert!(deserialized.models.contains_key("test-model"));
        let model = &deserialized.models["test-model"];
        let cost = model.cost.as_ref().unwrap();
        assert_eq!(cost.input, Some(0.5));
        assert_eq!(cost.output, Some(1.5));
    }

    #[test]
    fn catalog_index_roundtrip_json() {
        let mut providers: CatalogIndex = HashMap::new();
        providers.insert(
            "test-provider".into(),
            CatalogProvider {
                name: "Test".into(),
                env: vec![],
                npm: "@ai-sdk/openai".into(),
                api: Some("https://test.api/v1".into()),
                models: HashMap::from([(
                    "test-model".into(),
                    CatalogModel {
                        limit: None,
                        cost: None,
                        provider: None,
                        ..Default::default()
                    },
                )]),
            },
        );

        let json = serde_json::to_string_pretty(&providers).unwrap();
        let deserialized: CatalogIndex = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.len(), 1);
        assert!(deserialized.contains_key("test-provider"));
    }

    #[test]
    fn catalog_provider_missing_optional_fields() {
        let json = r#"{
            "name": "Minimal",
            "npm": "@ai-sdk/openai",
            "models": {}
        }"#;
        let provider: CatalogProvider = serde_json::from_str(json).unwrap();
        assert_eq!(provider.name, "Minimal");
        assert!(provider.env.is_empty());
        assert!(provider.api.is_none());
        assert!(provider.models.is_empty());
    }

    #[test]
    fn catalog_model_missing_cost_and_provider() {
        let json = r#"{
            "name": "Test",
            "npm": "@ai-sdk/openai",
            "api": "https://test.api/v1",
            "models": {
                "m1": { "limit": {"context": 64000} }
            }
        }"#;
        let provider: CatalogProvider = serde_json::from_str(json).unwrap();
        let model = &provider.models["m1"];
        assert_eq!(model.limit.as_ref().unwrap().context, Some(64000));
        assert!(model.cost.is_none());
        assert!(model.provider.is_none());
    }

    #[test]
    fn catalog_provider_resolve_api_key_from_env() {
        let (_tmp, state_dir) = temp_state_dir();
        let provider = CatalogProvider {
            name: "Test".into(),
            env: vec!["MAKI_TEST_UNUSED_VAR_1"]
                .into_iter()
                .map(|s| s.to_string())
                .collect(),
            npm: "@ai-sdk/openai".into(),
            api: None,
            models: HashMap::new(),
        };
        let provider_data = ProviderData::new(
            "test".into(),
            &provider,
            EndpointType::ChatCompletions,
            HashMap::new(),
        );
        // No env var set — returns None (no OPENCODE_API_KEY in env)
        assert!(provider_data.resolve_api_key(&state_dir).is_none());
    }

    #[test]
    fn catalog_provider_resolve_api_key_anthropic_fallback() {
        let (_tmp, state_dir) = temp_state_dir();
        let provider = CatalogProvider {
            name: "Anthropic".into(),
            env: vec!["ANTHROPIC_SECRET_KEY"]
                .into_iter()
                .map(|s| s.to_string())
                .collect(),
            npm: "@ai-sdk/anthropic".into(),
            api: None,
            models: HashMap::new(),
        };
        let provider_data = ProviderData::new(
            "anthropic".into(),
            &provider,
            EndpointType::Messages,
            HashMap::new(),
        );
        // ANTHROPIC_SECRET_KEY is not set.
        assert!(provider_data.resolve_api_key(&state_dir).is_none());
    }

    #[test]
    fn catalog_provider_build_auth_no_key_returns_none() {
        let (_tmp, state_dir) = temp_state_dir();
        let provider = CatalogProvider {
            name: "Test".into(),
            env: vec![],
            npm: "@ai-sdk/openai-compatible".into(),
            api: None,
            models: HashMap::new(),
        };
        let provider_data = ProviderData::new(
            "test".into(),
            &provider,
            EndpointType::ChatCompletions,
            HashMap::new(),
        );
        // No env vars and no OPENCODE_API_KEY fallback — no auth
        assert!(matches!(
            provider_data.build_auth(&state_dir).unwrap(),
            Authentication::NoAuth
        ));
    }

    #[test]
    fn catalog_provider_build_auth_public_fallback() {
        let (_tmp, state_dir) = temp_state_dir();
        let provider = CatalogProvider {
            name: "Test".into(),
            env: vec![UNSET_KEY_ENV.into()],
            npm: "@ai-sdk/openai-compatible".into(),
            api: None,
            models: HashMap::new(),
        };
        let provider_data = ProviderData::new(
            "opencode".into(),
            &provider,
            EndpointType::ChatCompletions,
            HashMap::new(),
        );
        let auth = provider_data.build_auth(&state_dir).unwrap();
        match auth {
            Authentication::FreeKey(resolved, _) => {
                assert_eq!(resolved.header_list()[0].0, "authorization");
                assert_eq!(resolved.header_list()[0].1, "Bearer public");
            }
            _ => panic!("expected FreeKey"),
        }
    }

    #[test]
    fn catalog_provider_build_auth_key_based() {
        let (_tmp, state_dir) = temp_state_dir();
        unsafe { std::env::set_var("MAKI_TEST_AUTH_KEY", "sk-real-key") };
        let provider = CatalogProvider {
            name: "Test".into(),
            env: vec!["MAKI_TEST_AUTH_KEY"]
                .into_iter()
                .map(|s| s.to_string())
                .collect(),
            npm: "@ai-sdk/openai-compatible".into(),
            api: None,
            models: HashMap::new(),
        };
        let provider_data = ProviderData::new(
            "test".into(),
            &provider,
            EndpointType::ChatCompletions,
            HashMap::new(),
        );
        let auth = provider_data.build_auth(&state_dir).unwrap();
        match auth {
            Authentication::KeyBased(resolved) => {
                assert_eq!(resolved.header_list()[0].0, "authorization");
                assert_eq!(resolved.header_list()[0].1, "Bearer sk-real-key");
            }
            _ => panic!("expected KeyBased"),
        }
        unsafe { std::env::remove_var("MAKI_TEST_AUTH_KEY") };
    }

    #[test]
    fn catalog_provider_build_auth_x_api_key() {
        let (_tmp, state_dir) = temp_state_dir();
        unsafe { std::env::set_var("MAKI_TEST_ANTHROPIC_KEY", "sk-ant-key") };
        let provider = CatalogProvider {
            name: "Anthropic".into(),
            env: vec!["MAKI_TEST_ANTHROPIC_KEY"]
                .into_iter()
                .map(|s| s.to_string())
                .collect(),
            npm: "@ai-sdk/anthropic".into(),
            api: None,
            models: HashMap::new(),
        };
        let provider_data = ProviderData::new(
            "anthropic".into(),
            &provider,
            EndpointType::Messages,
            HashMap::new(),
        );
        let auth = provider_data.build_auth(&state_dir).unwrap();
        match auth {
            Authentication::KeyBased(resolved) => {
                assert_eq!(resolved.header_list()[0].0, "x-api-key");
                assert_eq!(resolved.header_list()[0].1, "sk-ant-key");
            }
            _ => panic!("expected KeyBased"),
        }
        unsafe { std::env::remove_var("MAKI_TEST_ANTHROPIC_KEY") };
    }

    #[test]
    fn catalog_to_data_filters_nonfree_without_key() {
        let (_tmp, state_dir) = temp_state_dir();
        let mut models = HashMap::new();
        models.insert(
            "paid-model".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(1.0),
                    output: Some(2.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );
        models.insert(
            "free-model".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(0.0),
                    output: Some(0.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );

        let mut providers: CatalogIndex = HashMap::new();
        providers.insert(
            "some-vendor".into(),
            CatalogProvider {
                name: "Vendor".into(),
                env: vec!["MAKI_TEST_VENDOR_KEY_60924".into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://vendor.api/v1".into()),
                models,
            },
        );

        let result = CatalogData::from_index(providers, &state_dir);
        // No key filter — all models pass regardless of key status
        let vendor = result.providers.get("some-vendor").unwrap();
        assert_eq!(vendor.models.len(), 2, "all models included");
    }

    #[test]
    fn catalog_to_data_opencode_free_models_without_key() {
        let (_tmp, state_dir) = temp_state_dir();
        let mut models = HashMap::new();
        models.insert(
            "paid-model".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(5.0),
                    output: Some(25.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );
        models.insert(
            "free-model".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(0.0),
                    output: Some(0.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );

        let mut providers = HashMap::new();
        providers.insert(
            "opencode".into(),
            CatalogProvider {
                name: "Opencode".into(),
                env: vec![UNSET_KEY_ENV.into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://opencode.ai/zen/v1".into()),
                models,
            },
        );

        let result = CatalogData::from_index(providers, &state_dir);
        // No key filter — all models pass regardless of key status
        let opencode = result.providers.get("opencode").unwrap();
        assert_eq!(opencode.models.len(), 2, "all models included");
        assert!(matches!(
            opencode.build_auth(&state_dir).unwrap(),
            Authentication::FreeKey(..)
        ));
    }

    #[test_case("free-model", true; "free_opencode_model_is_free")]
    #[test_case("paid-output-model", false; "free_input_paid_output_is_not_free")]
    fn model_is_free_uses_catalog_definition(model_id: &str, expected: bool) {
        let (_tmp, state_dir) = temp_state_dir();
        let models = HashMap::from([
            (
                "free-model".into(),
                CatalogModel {
                    limit: None,
                    cost: Some(CatalogCost {
                        input: Some(0.0),
                        output: Some(0.0),
                        cache_read: None,
                        cache_write: None,
                    }),
                    provider: None,
                    ..Default::default()
                },
            ),
            (
                "paid-output-model".into(),
                CatalogModel {
                    limit: None,
                    cost: Some(CatalogCost {
                        input: Some(0.0),
                        output: Some(25.0),
                        cache_read: None,
                        cache_write: None,
                    }),
                    provider: None,
                    ..Default::default()
                },
            ),
        ]);
        let index: CatalogIndex = HashMap::from([(
            "opencode".into(),
            CatalogProvider {
                name: "Opencode".into(),
                env: vec!["OPENCODE_API_KEY".into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://opencode.ai/zen/v1".into()),
                models,
            },
        )]);
        super::seed_catalog_for_tests(index, state_dir);

        let model = super::Model::from_spec(&format!("opencode/{model_id}")).unwrap();
        assert_eq!(model.is_free(), expected);
    }

    #[test_case("vision-model", true; "catalog_marks_model_as_vision")]
    #[test_case("text-model", false; "catalog_marks_model_as_text_only")]
    fn supports_vision_falls_back_to_catalog_for_builtins(model_id: &str, expected: bool) {
        let (_tmp, state_dir) = temp_state_dir();
        let models = HashMap::from([
            (
                "vision-model".into(),
                CatalogModel {
                    attachment: Some(true),
                    ..Default::default()
                },
            ),
            ("text-model".into(), CatalogModel::default()),
        ]);
        let index: CatalogIndex = HashMap::from([(
            "opencode-go".into(),
            CatalogProvider {
                name: "Opencode Go".into(),
                env: vec!["OPENCODE_API_KEY".into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://opencode.ai/zen/go/v1".into()),
                models,
            },
        )]);
        super::seed_catalog_for_tests(index, state_dir);

        let model = super::Model::from_spec(&format!("opencode-go/{model_id}")).unwrap();
        assert_eq!(model.supports_vision(), expected);
    }

    /// models.dev lists every model a provider ships, so it can answer for the
    /// ones our table has never seen. Curated rows are checked against the
    /// provider's own pricing page, so they still beat a catalog that may be
    /// carrying a stale rate.
    #[test]
    fn catalog_answers_only_for_models_the_static_table_misses() {
        let (_tmp, state_dir) = temp_state_dir();
        super::seed_catalog_for_tests(builtin_catalog(), state_dir);

        let unlisted = Model::from_spec(&format!("{BUILTIN_SLUG}/{UNLISTED_MODEL}")).unwrap();
        assert_eq!(unlisted.pricing.input, UNLISTED_INPUT_PRICE);
        assert_eq!(unlisted.pricing.output, UNLISTED_OUTPUT_PRICE);
        assert_eq!(unlisted.pricing.cache_read, UNLISTED_CACHE_READ);
        assert_eq!(unlisted.context_window, UNLISTED_CONTEXT);
        assert_eq!(unlisted.max_output_tokens, Some(UNLISTED_OUTPUT));
        assert!(unlisted.supports_vision());
        assert!(
            !unlisted.supports_thinking(),
            "the spec default is true, so only the catalog can say no"
        );

        let curated = curated_row();
        let listed = Model::from_spec(&format!("{BUILTIN_SLUG}/{}", curated_flash())).unwrap();
        assert_eq!(
            Some(listed.pricing.input),
            curated.pricing.as_ref().map(|pricing| pricing.input)
        );
        assert_eq!(Some(listed.context_window), curated.context_window);
    }

    /// An exact row that states no price hands the field to models.dev, so a
    /// model launched before the provider published a rate (glm-5.4 shipped
    /// coding-plan-only) picks the catalog's up the day it lists one, while
    /// everything the row does state stays authoritative.
    #[test]
    fn an_exact_row_without_pricing_reads_the_catalog() {
        let (_tmp, state_dir) = temp_state_dir();
        const CATALOG_INPUT: f64 = 1.4;
        const CATALOG_OUTPUT: f64 = 4.4;
        let models = HashMap::from([("glm-5.4".into(), priced_row(CATALOG_INPUT, CATALOG_OUTPUT))]);
        let index = catalog_index(
            "zai",
            "@ai-sdk/openai-compatible",
            Some("https://api.z.ai/api/paas/v4"),
            models,
        );
        super::seed_catalog_for_tests(index, state_dir);

        let model = Model::from_spec("zai/glm-5.4").unwrap();
        assert_eq!(model.pricing.input, CATALOG_INPUT);
        assert_eq!(model.pricing.output, CATALOG_OUTPUT);
        assert_eq!(model.context_window, 1_000_000, "the row keeps its word");
        assert!(model.supports_vision());
    }

    /// Curated rows match by prefix, so `grok-4.6` answers for every id
    /// starting with it. That guess loses to models.dev naming the exact model,
    /// or the next release in an existing family bills at its predecessor's
    /// rates forever without ever looking stale. A date stamp is the exception:
    /// it names the same model, so the curated row keeps it.
    #[test]
    fn a_relative_matched_by_prefix_loses_to_the_catalog_naming_the_model() {
        let (_tmp, state_dir) = temp_state_dir();
        super::seed_catalog_for_tests(builtin_catalog(), state_dir);
        let curated = curated_row();

        let sibling = Model::from_spec(&format!("{BUILTIN_SLUG}/{}", sibling_model())).unwrap();
        assert_eq!(sibling.pricing.input, UNLISTED_INPUT_PRICE);
        assert_eq!(sibling.context_window, UNLISTED_CONTEXT);
        assert_eq!(sibling.max_output_tokens, Some(UNLISTED_OUTPUT));
        assert!(
            !sibling.supports_vision(),
            "the curated relative has vision"
        );
        assert_eq!(
            Some(sibling.family),
            curated.family,
            "which dialect a model speaks is still the relative's answer to give"
        );

        let snapshot = Model::from_spec(&format!(
            "{BUILTIN_SLUG}/{}{SNAPSHOT_SUFFIX}",
            curated_flash()
        ))
        .unwrap();
        assert_eq!(
            Some(snapshot.pricing.input),
            curated.pricing.as_ref().map(|pricing| pricing.input)
        );
    }

    /// The catalog only outranks a relative where it has something to say.
    /// Every field it leaves out keeps falling through, first to the relative
    /// and then to the spec, or reading models.dev would cost a model the
    /// metadata it already had.
    #[test]
    fn fields_the_catalog_omits_fall_through() {
        let (_tmp, state_dir) = temp_state_dir();
        super::seed_catalog_for_tests(builtin_catalog(), state_dir);
        let curated = curated_row();
        let spec = ProviderRegistry::for_slug(BUILTIN_SLUG).unwrap();

        let quiet = Model::from_spec(&format!("{BUILTIN_SLUG}/{}", quiet_sibling_model())).unwrap();
        assert_eq!(
            quiet.pricing.input, UNLISTED_INPUT_PRICE,
            "the catalog priced it, so it has to be the one answering below"
        );
        assert_eq!(Some(quiet.context_window), curated.context_window);
        assert_eq!(quiet.max_output_tokens, curated.max_output_tokens);
        assert_eq!(Some(quiet.supports_vision()), curated.supports_vision);
        assert_eq!(quiet.supports_thinking(), spec.supports_thinking);
    }

    /// models.dev leaves `limit` off plenty of entries, and a builtin spec
    /// carries a real number for its provider (xAI serves 500k context)
    /// against the 128k/64k the catalog guesses for everyone else. An
    /// unpublished limit must not read as a published one, or every gap in the
    /// catalog silently shrinks the window we paid for.
    #[test]
    fn a_limit_the_catalog_omits_falls_through_to_the_manifest() {
        let (_tmp, state_dir) = temp_state_dir();
        let index = single_provider_catalog(
            BUILTIN_SLUG,
            "@ai-sdk/openai-compatible",
            Some(BUILTIN_BASE_URL),
        );
        super::seed_catalog_for_tests(index, state_dir);

        let spec = ProviderRegistry::for_slug(BUILTIN_SLUG).unwrap();
        let model = Model::from_spec(&format!("{BUILTIN_SLUG}/{UNLISTED_MODEL}")).unwrap();

        assert_eq!(
            model.pricing.input, UNLISTED_INPUT_PRICE,
            "the catalog entry has to be the one answering, or the limits below prove nothing"
        );
        assert_eq!(model.context_window, spec.fallback_context_window);
        assert_eq!(model.max_output_tokens, spec.fallback_max_output);
    }

    /// Every builtin the catalog covers reaches its metadata, whichever SDK it
    /// publishes, whether it lists a base URL at all, and whatever id it goes by
    /// there. None of them may reach the provider map: they have a client of
    /// their own, so a second entry would show up twice in the login pickers.
    #[test_case("anthropic", "anthropic", "@ai-sdk/anthropic", None; "sdk we speak but no base url")]
    #[test_case("xai", "xai", "@ai-sdk/openai-compatible", Some("https://api.x.ai/v1"); "everything it takes to be servable")]
    #[test_case("openai", "openai", "@ai-sdk/openai", Some("https://api.openai.com/v1"); "sdk we do not speak")]
    #[test_case("google", "google", "@ai-sdk/google", None; "sdk we do not speak and no base url")]
    #[test_case("zai", "zai", "@ai-sdk/openai-compatible", Some("https://api.z.ai/api/paas/v4"); "pay as you go rates")]
    #[test_case("github-copilot", "copilot", "@ai-sdk/openai-compatible", Some("https://api.githubcopilot.com"); "renamed")]
    #[test_case("regolo-ai", "regolo", "@ai-sdk/openai-compatible", Some("https://api.regolo.ai/v1"); "renamed too")]
    #[test_case("openrouter", "openrouter", "@openrouter/ai-sdk-provider", Some("https://openrouter.ai/api/v1"); "bundled plugin with a vendor sdk")]
    #[test_case("mistral", "mistral", "@ai-sdk/mistral", None; "bundled plugin with no base url")]
    #[test_case("deepseek", "deepseek", "@ai-sdk/openai-compatible", Some("https://api.deepseek.com"); "bundled plugin the catalog could serve")]
    fn builtins_keep_their_catalog_metadata(
        catalog_id: &str,
        slug: &str,
        npm: &str,
        api: Option<&str>,
    ) {
        let (_tmp, state_dir) = temp_state_dir();
        let data =
            CatalogData::from_index(single_provider_catalog(catalog_id, npm, api), &state_dir);

        assert!(data.model_meta(slug, UNLISTED_MODEL).is_some());
        assert!(data.provider(slug).is_none());
        assert!(data.provider(catalog_id).is_none());
    }

    /// The plan prepaid its models, so it is never served and its zeros never
    /// price anything. Its limits still describe a model only the plan lists,
    /// and the provider's own entry wins wherever it has the model.
    #[test]
    fn plan_route_lends_limits_but_never_rates() {
        let (_tmp, state_dir) = temp_state_dir();
        let plan_rows = HashMap::from([
            (UNLISTED_MODEL.into(), documented_row(true)),
            (LISTED_MODEL.into(), documented_row(true)),
        ]);
        let own_rows = HashMap::from([(
            LISTED_MODEL.into(),
            priced_row(PAID_INPUT_PRICE, UNLISTED_OUTPUT_PRICE),
        )]);
        let mut index = catalog_index(ZAI_PLAN_ID, CHAT_NPM, Some(CATALOG_API_URL), plan_rows);
        index.extend(catalog_index(
            ZAI_SLUG,
            CHAT_NPM,
            Some(CATALOG_API_URL),
            own_rows,
        ));
        let data = CatalogData::from_index(index, &state_dir);

        assert!(data.provider(ZAI_PLAN_ID).is_none());
        assert!(data.model_meta(ZAI_PLAN_ID, UNLISTED_MODEL).is_none());
        let lent = data.model_meta(ZAI_SLUG, UNLISTED_MODEL).unwrap();
        assert_eq!(lent.context, Some(UNLISTED_CONTEXT));
        assert_eq!(lent.supports_vision, Some(true));
        assert!(lent.pricing.is_none());
        let own = data.model_meta(ZAI_SLUG, LISTED_MODEL).unwrap();
        assert_eq!(
            own.pricing.as_ref().map(|pricing| pricing.input),
            Some(PAID_INPUT_PRICE)
        );
        assert_eq!(own.context, None, "the provider's own row is the answer");
    }

    /// A rename only helps when the catalog id is not a slug we ship.
    /// Otherwise the plain lookup already finds it.
    #[test]
    fn renamed_builtins_map_a_foreign_id_onto_a_slug_we_ship() {
        for (catalog_id, slug) in super::BUILTIN_CATALOG_IDS {
            assert!(!ProviderRegistry::is_shipped(catalog_id), "{catalog_id}");
            assert!(ProviderRegistry::is_shipped(slug), "{slug}");
        }
    }

    /// Rates, limits and both capability flags, the shape of a fully
    /// documented models.dev row.
    fn documented_row(vision: bool) -> CatalogModel {
        CatalogModel {
            limit: Some(CatalogLimits {
                context: Some(UNLISTED_CONTEXT),
                input: None,
                output: Some(UNLISTED_OUTPUT),
            }),
            cost: Some(CatalogCost {
                input: Some(UNLISTED_INPUT_PRICE),
                output: Some(UNLISTED_OUTPUT_PRICE),
                cache_read: Some(UNLISTED_CACHE_READ),
                cache_write: None,
            }),
            attachment: Some(vision),
            reasoning: Some(false),
            ..Default::default()
        }
    }

    /// A price and nothing else, the shape models.dev really ships for a chunk
    /// of its catalog, so a test can tell "the catalog answered" apart from
    /// "the catalog had nothing to say about this field".
    fn priced_row(input: f64, output: f64) -> CatalogModel {
        CatalogModel {
            cost: Some(CatalogCost {
                input: Some(input),
                output: Some(output),
                cache_read: None,
                cache_write: None,
            }),
            ..Default::default()
        }
    }

    /// `poe/novita/glm-4.6` ships `0/0`, and a zero that survives here becomes
    /// `"max_tokens": 0` on the wire and a window that overflows on every turn.
    #[test_case(Some(0),       Some(0),       None,            None            ; "zero_is_not_a_limit")]
    #[test_case(Some(0),       Some(32_768),  None,            Some(32_768)    ; "only_the_zero_half_is_dropped")]
    #[test_case(Some(131_072), Some(32_768),  Some(131_072),   Some(32_768)    ; "real_limits_are_kept")]
    #[test_case(None,          None,          None,            None            ; "an_absent_limit_stays_absent")]
    fn a_published_zero_limit_is_read_as_no_limit(
        context: Option<u32>,
        output: Option<u32>,
        expected_context: Option<u32>,
        expected_output: Option<u32>,
    ) {
        let meta = parse_model(&CatalogModel {
            limit: Some(CatalogLimits {
                context,
                input: None,
                output,
            }),
            ..Default::default()
        });

        assert_eq!(meta.context, expected_context);
        assert_eq!(meta.output, expected_output);
    }

    fn catalog_index(
        catalog_id: &str,
        npm: &str,
        api: Option<&str>,
        models: HashMap<String, CatalogModel>,
    ) -> CatalogIndex {
        HashMap::from([(
            catalog_id.into(),
            CatalogProvider {
                name: catalog_id.into(),
                env: Vec::new(),
                npm: npm.into(),
                api: api.map(Into::into),
                models,
            },
        )])
    }

    fn single_provider_catalog(catalog_id: &str, npm: &str, api: Option<&str>) -> CatalogIndex {
        let models = HashMap::from([(
            UNLISTED_MODEL.into(),
            priced_row(UNLISTED_INPUT_PRICE, UNLISTED_OUTPUT_PRICE),
        )]);
        catalog_index(catalog_id, npm, api, models)
    }

    fn curated_row() -> &'static ModelEntry {
        &ProviderRegistry::get(BUILTIN_SLUG).unwrap().models()[0]
    }

    fn curated_flash() -> &'static str {
        &curated_row().prefixes[0]
    }

    fn sibling_model() -> String {
        format!("{}{SIBLING_SUFFIX}", curated_flash())
    }

    fn quiet_sibling_model() -> String {
        format!("{}{QUIET_SIBLING_SUFFIX}", curated_flash())
    }

    /// One row per rung of the order: a model the table misses, the curated id,
    /// its dated snapshot, a relative, and a relative the catalog only prices.
    fn builtin_catalog() -> CatalogIndex {
        let stale = || priced_row(STALE_CATALOG_PRICE, STALE_CATALOG_PRICE);
        let models = HashMap::from([
            (UNLISTED_MODEL.into(), documented_row(true)),
            (curated_flash().into(), stale()),
            (format!("{}{SNAPSHOT_SUFFIX}", curated_flash()), stale()),
            (sibling_model(), documented_row(false)),
            (
                quiet_sibling_model(),
                priced_row(UNLISTED_INPUT_PRICE, UNLISTED_OUTPUT_PRICE),
            ),
        ]);
        catalog_index(
            BUILTIN_SLUG,
            "@ai-sdk/openai-compatible",
            Some(BUILTIN_BASE_URL),
            models,
        )
    }

    /// Opencode and catalog providers answer by the wire the catalog serves
    /// them on: chat completions sends a level for `adaptive`, the messages
    /// wire spells the mode itself. A Zen id can name its sub-provider.
    #[test_case("opencode/listed", Some(Effort::High) ; "zen_on_chat_completions")]
    #[test_case("opencode/messages-sub/listed", None ; "zen_sub_provider_on_messages")]
    #[test_case("opencode-go/listed", None ; "go_on_messages")]
    #[test_case("chat-catalog/listed", Some(Effort::High) ; "catalog_provider_on_chat_completions")]
    #[test_case("messages-sub/listed", None ; "catalog_provider_on_messages")]
    fn adaptive_effort_follows_the_catalog_wire(spec: &str, expected: Option<Effort>) {
        let (_tmp, state_dir) = temp_state_dir();
        let index = [
            ("opencode", CHAT_NPM),
            ("opencode-go", MESSAGES_NPM),
            ("messages-sub", MESSAGES_NPM),
            ("chat-catalog", CHAT_NPM),
        ]
        .into_iter()
        .flat_map(|(id, npm)| {
            let models = HashMap::from([(LISTED_MODEL.into(), CatalogModel::default())]);
            catalog_index(id, npm, Some(CATALOG_API_URL), models)
        })
        .collect();
        super::seed_catalog_for_tests(index, state_dir);

        assert_eq!(Model::from_spec(spec).unwrap().adaptive_effort(), expected);
    }

    #[test]
    fn catalog_miss_falls_back_to_family() {
        let (_tmp, state_dir) = temp_state_dir();
        super::warm_empty_catalog_for_tests(state_dir);

        let model = super::Model::from_spec("opencode-go/unlisted-model").unwrap();
        assert!(!model.supports_vision());
    }

    /// The catalog is the last word before the family guess, so anything more
    /// specific still wins. Only discovery can be exercised here: the builtins
    /// the catalog keeps (`opencode`, `opencode-go`) list no spec models.
    #[test]
    fn discovery_beats_catalog_vision() {
        let (_tmp, state_dir) = temp_state_dir();
        let models = HashMap::from([(
            "omen-alpha".into(),
            CatalogModel {
                attachment: Some(true),
                ..Default::default()
            },
        )]);
        let index: CatalogIndex = HashMap::from([(
            "opencode-go".into(),
            CatalogProvider {
                name: "Opencode Go".into(),
                env: vec!["OPENCODE_API_KEY".into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://opencode.ai/zen/go/v1".into()),
                models,
            },
        )]);
        super::seed_catalog_for_tests(index, state_dir);
        crate::model_registry::set_known_models(
            "opencode-go",
            vec![ModelInfo {
                supports_vision: Some(false),
                ..ModelInfo::id_only("omen-alpha".into())
            }],
        );

        let model = super::Model::from_spec("opencode-go/omen-alpha").unwrap();
        assert!(
            !model.supports_vision(),
            "discovery must win over catalog metadata"
        );
    }

    #[test]
    fn catalog_to_data_opencode_all_models_with_key() {
        let (_tmp, state_dir) = temp_state_dir();
        let mut models = HashMap::new();
        models.insert(
            "paid-model".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(5.0),
                    output: Some(25.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );
        models.insert(
            "free-model".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(0.0),
                    output: Some(0.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );

        let mut providers = HashMap::new();
        providers.insert(
            "opencode".into(),
            CatalogProvider {
                name: "Opencode".into(),
                env: vec!["MAKI_TEST_OPENCODE_ALL_81274".into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://opencode.ai/zen/v1".into()),
                models,
            },
        );

        unsafe { std::env::set_var("MAKI_TEST_OPENCODE_ALL_81274", "real-key") };
        let result = CatalogData::from_index(providers, &state_dir);

        // With key set, has_api_key is true, so all models pass
        let opencode = result.providers.get("opencode").unwrap();
        assert!(opencode.models.contains_key("free-model"));
        assert!(opencode.models.contains_key("paid-model"));
        assert!(matches!(
            opencode.build_auth(&state_dir).unwrap(),
            Authentication::KeyBased(_)
        ));
        unsafe { std::env::remove_var("MAKI_TEST_OPENCODE_ALL_81274") };
    }

    fn opencode_catalog_with_free_and_paid(_env_var: &str) -> CatalogIndex {
        let mut models = HashMap::new();
        models.insert(
            "paid-model".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(5.0),
                    output: Some(25.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );
        models.insert(
            "free-model".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(0.0),
                    output: Some(0.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );
        let mut providers = HashMap::new();
        providers.insert(
            "opencode".into(),
            CatalogProvider {
                name: "Opencode".into(),
                env: vec![],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://opencode.ai/zen/v1".into()),
                models,
            },
        );
        providers
    }

    #[test]
    fn catalog_to_data_opencode_hides_free_models_when_disabled() {
        let (_tmp, state_dir) = temp_state_dir();
        let index = opencode_catalog_with_free_and_paid("unused");
        let result = CatalogData::from_index(index, &state_dir);

        let opencode = result.providers.get("opencode").unwrap();
        assert!(opencode.models.contains_key("free-model"));
        assert!(opencode.models.contains_key("paid-model"));
        assert!(matches!(
            opencode.build_auth(&state_dir).unwrap(),
            Authentication::FreeKey(..)
        ));
        // The public key unlocks only free models, and those need the opt-in.
        assert!(opencode.available_models(&state_dir, false).is_empty());
    }

    #[test]
    fn catalog_to_data_all_models_with_key() {
        let (_tmp, state_dir) = temp_state_dir();
        let mut models = HashMap::new();
        models.insert(
            "cheap".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(0.0),
                    output: Some(0.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );
        models.insert(
            "freebie".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(0.0),
                    output: Some(0.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );

        let mut providers: CatalogIndex = HashMap::new();
        providers.insert(
            "some-vendor".into(),
            CatalogProvider {
                name: "Vendor".into(),
                env: vec!["MAKI_TEST_VENDOR_KEY_81274".into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://vendor.api/v1".into()),
                models,
            },
        );

        unsafe { std::env::set_var("MAKI_TEST_VENDOR_KEY_81274", "test-key") };
        let result = CatalogData::from_index(providers, &state_dir);
        unsafe { std::env::remove_var("MAKI_TEST_VENDOR_KEY_81274") };

        assert!(
            result
                .providers
                .get("some-vendor")
                .unwrap()
                .models
                .contains_key("cheap")
        );
        assert!(
            result
                .providers
                .get("some-vendor")
                .unwrap()
                .models
                .contains_key("freebie")
        );
    }

    #[test]
    fn catalog_to_data_skips_providers_without_api_url() {
        let (_tmp, state_dir) = temp_state_dir();
        let mut providers = HashMap::new();
        providers.insert(
            "no-api".into(),
            CatalogProvider {
                name: "No API".into(),
                env: vec![],
                npm: "@ai-sdk/openai-compatible".into(),
                api: None,
                models: HashMap::new(),
            },
        );

        let result = CatalogData::from_index(providers, &state_dir);
        assert!(result.providers.is_empty());
    }

    #[test]
    fn catalog_to_data_handles_model_id_collisions() {
        let (_tmp, state_dir) = temp_state_dir();
        let mut models: HashMap<String, CatalogModel> = HashMap::new();
        models.insert(
            "shared-model".into(),
            CatalogModel {
                limit: Some(CatalogLimits {
                    context: Some(64_000),
                    input: Some(64_000),
                    output: Some(8_000),
                }),
                cost: Some(CatalogCost {
                    input: Some(0.0),
                    output: Some(0.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );

        let mut providers = HashMap::new();

        // Provider "opencode" has "shared-model"
        providers.insert(
            "opencode".into(),
            CatalogProvider {
                name: "Opencode".into(),
                env: vec!["OPENCODE_API_KEY".into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://opencode.ai/zen/v1".into()),
                models: models.clone(),
            },
        );

        // Provider "other-vendor" also has "shared-model"
        providers.insert(
            "other-vendor".into(),
            CatalogProvider {
                name: "Other".into(),
                env: vec!["MAKI_TEST_OTHER_KEY_COLLISION".into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://other.api/v1".into()),
                models,
            },
        );

        unsafe { std::env::set_var("MAKI_TEST_OTHER_KEY_COLLISION", "key") };
        let result = CatalogData::from_index(providers, &state_dir);
        unsafe { std::env::remove_var("MAKI_TEST_OTHER_KEY_COLLISION") };

        // Both providers' entries are preserved
        assert!(
            result
                .providers
                .get("opencode")
                .unwrap()
                .models
                .contains_key("shared-model")
        );
        assert!(
            result
                .providers
                .get("other-vendor")
                .unwrap()
                .models
                .contains_key("shared-model")
        );
        assert_eq!(result.providers.len(), 2);

        // lookup prefers the "opencode" provider
        // lookup expects "provider/model_id" format
        let (_meta, provider_data) = result.lookup("opencode", "shared-model").unwrap();
        assert_eq!(provider_data.slug, "opencode");
    }

    #[test]
    fn lookup_finds_opencode_own_models() {
        let (_tmp, state_dir) = temp_state_dir();
        let mut models = HashMap::new();
        models.insert(
            "opus".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(0.0),
                    output: Some(0.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );
        let mut providers = HashMap::new();
        providers.insert(
            "opencode".into(),
            CatalogProvider {
                name: "Opencode".into(),
                env: vec!["OPENCODE_API_KEY".into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://opencode.ai/zen/v1".into()),
                models,
            },
        );

        let data = CatalogData::from_index(providers, &state_dir);
        let (_meta, provider_data) = data.lookup("opencode", "opus").unwrap();
        assert_eq!(provider_data.slug, "opencode");
    }

    #[test]
    fn lookup_finds_model_id_with_slashes() {
        let (_tmp, state_dir) = temp_state_dir();
        let mut models = HashMap::new();
        models.insert(
            "openai/gpt-oss-120b".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(0.0),
                    output: Some(0.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );
        let mut providers = HashMap::new();
        providers.insert(
            "nvidia".into(),
            CatalogProvider {
                name: "NVIDIA".into(),
                env: vec!["MAKI_TEST_NVIDIA_KEY_LOOKUP".into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://nvapi.xyz/v1".into()),
                models,
            },
        );

        unsafe { std::env::set_var("MAKI_TEST_NVIDIA_KEY_LOOKUP", "key") };
        let data = CatalogData::from_index(providers, &state_dir);
        unsafe { std::env::remove_var("MAKI_TEST_NVIDIA_KEY_LOOKUP") };

        // Entry is stored as ("nvidia", "openai/gpt-oss-120b")
        let (_meta, provider_data) = data.lookup("nvidia", "openai/gpt-oss-120b").unwrap();
        assert_eq!(provider_data.slug, "nvidia");
    }

    #[test]
    fn lookup_spec_is_sub_provider_plus_model_id() {
        let (_tmp, state_dir) = temp_state_dir();
        // Simulates the stream_message pattern:
        // lookup key = "{sub_provider}/{model.id}"
        // e.g. "nvidia/openai/gpt-oss-120b"
        let mut models = HashMap::new();
        models.insert(
            "openai/gpt-oss-120b".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(0.0),
                    output: Some(0.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );
        let mut providers = HashMap::new();
        providers.insert(
            "nvidia".into(),
            CatalogProvider {
                name: "NVIDIA".into(),
                env: vec!["MAKI_TEST_NVIDIA_DIRECT".into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://nvapi.xyz/v1".into()),
                models,
            },
        );

        unsafe { std::env::set_var("MAKI_TEST_NVIDIA_DIRECT", "key") };
        let data = CatalogData::from_index(providers, &state_dir);
        unsafe { std::env::remove_var("MAKI_TEST_NVIDIA_DIRECT") };

        // The lookup key constructed by stream_message:
        // format!("{}/{}", sub_provider, model.id)
        // = "nvidia/openai/gpt-oss-120b"
        let _key = format!("{}/{}", "nvidia", "openai/gpt-oss-120b");
        let (_meta, provider_data) = data.lookup("nvidia", "openai/gpt-oss-120b").unwrap();
        assert_eq!(provider_data.slug, "nvidia");
    }

    #[test]
    fn lookup_nested_model_id_uses_sub_provider_key() {
        let (_tmp, state_dir) = temp_state_dir();
        let mut models = HashMap::new();
        models.insert(
            "deepseek-ai/DeepSeek-R1".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(0.0),
                    output: Some(0.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );
        let mut providers = HashMap::new();
        providers.insert(
            "fireworks".into(),
            CatalogProvider {
                name: "Fireworks".into(),
                env: vec!["MAKI_TEST_FIREWORKS_DEEP".into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://fireworks.ai/v1".into()),
                models,
            },
        );

        unsafe { std::env::set_var("MAKI_TEST_FIREWORKS_DEEP", "key") };
        let data = CatalogData::from_index(providers, &state_dir);
        unsafe { std::env::remove_var("MAKI_TEST_FIREWORKS_DEEP") };

        // stream_message constructs key as "{sub_provider}/{model.id}"
        // = "fireworks/deepseek-ai/DeepSeek-R1"
        let _key = format!("{}/{}", "fireworks", "deepseek-ai/DeepSeek-R1");
        let (_meta, provider_data) = data.lookup("fireworks", "deepseek-ai/DeepSeek-R1").unwrap();
        assert_eq!(provider_data.slug, "fireworks");
    }

    #[test]
    fn catalog_all_models_filters_keyless_providers() {
        let (_tmp, state_dir) = temp_state_dir();
        let auth_dir = state_dir.path().join("auth");
        std::fs::create_dir_all(&auth_dir).unwrap();
        std::fs::write(auth_dir.join("keyed.json"), r#"{"api_key": "sk-abc123"}"#).unwrap();

        let mut providers: CatalogIndex = HashMap::new();
        providers.insert(
            "keyed".into(),
            CatalogProvider {
                name: "Keyed".into(),
                env: vec![],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://keyed.api/v1".into()),
                models: HashMap::from([(
                    "m1".into(),
                    CatalogModel {
                        limit: None,
                        cost: None,
                        provider: None,
                        ..Default::default()
                    },
                )]),
            },
        );
        providers.insert(
            "keyless".into(),
            CatalogProvider {
                name: "Keyless".into(),
                env: vec![],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://keyless.api/v1".into()),
                models: HashMap::from([(
                    "m2".into(),
                    CatalogModel {
                        limit: None,
                        cost: Some(CatalogCost {
                            input: Some(5.0),
                            output: Some(10.0),
                            cache_read: None,
                            cache_write: None,
                        }),
                        provider: None,
                        ..Default::default()
                    },
                )]),
            },
        );

        let data = CatalogData::from_index(providers, &state_dir);
        assert_eq!(data.providers.len(), 2);

        let keyed = data.provider("keyed").unwrap();
        let keyed_ids: Vec<String> = keyed
            .available_models(&state_dir, true)
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(keyed_ids, ["m1"]);
        assert!(
            data.provider("keyless")
                .unwrap()
                .available_models(&state_dir, true)
                .is_empty()
        );
    }

    #[test]
    fn catalog_all_models_public_fallback_shows_only_free() {
        let (_tmp, state_dir) = temp_state_dir();
        let mut models = HashMap::new();
        models.insert(
            "free-model".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(0.0),
                    output: Some(0.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );
        models.insert(
            "paid-model".into(),
            CatalogModel {
                limit: None,
                cost: Some(CatalogCost {
                    input: Some(1.0),
                    output: Some(3.0),
                    cache_read: None,
                    cache_write: None,
                }),
                provider: None,
                ..Default::default()
            },
        );

        let mut providers = HashMap::new();
        providers.insert(
            "opencode".into(),
            CatalogProvider {
                name: "Opencode".into(),
                env: vec![UNSET_KEY_ENV.into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://opencode.ai/zen/v1".into()),
                models,
            },
        );

        let data = CatalogData::from_index(providers, &state_dir);

        let opencode = data.providers.get("opencode").unwrap();
        assert_eq!(opencode.models.len(), 2);
        let result = opencode.available_models(&state_dir, true);
        assert_eq!(
            result.len(),
            1,
            "public fallback should only show free models"
        );
        assert_eq!(result[0].id, "free-model");
        assert_eq!(result[0].pricing.as_ref().unwrap().input, 0.0);
    }

    #[test]
    fn catalog_lookup_finds_model_by_opencode_key() {
        let (_tmp, state_dir) = temp_state_dir();
        let mut models = HashMap::new();
        models.insert(
            "gpt-5.1-codex-mini".into(),
            CatalogModel {
                limit: Some(CatalogLimits {
                    context: Some(128_000),
                    input: None,
                    output: Some(16_384),
                }),
                cost: Some(CatalogCost {
                    input: Some(1.0),
                    output: Some(5.0),
                    cache_read: Some(0.1),
                    cache_write: Some(0.2),
                }),
                provider: None,
                ..Default::default()
            },
        );

        let mut providers: CatalogIndex = HashMap::new();
        providers.insert(
            "opencode".into(),
            CatalogProvider {
                name: "OpenCode Zen".into(),
                env: vec!["OPENCODE_API_KEY".into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://opencode.ai/zen/v1".into()),
                models,
            },
        );

        let data = CatalogData::from_index(providers, &state_dir);

        let (meta, provider_data) = data.lookup("opencode", "gpt-5.1-codex-mini").unwrap();
        assert_eq!(provider_data.slug, "opencode");
        assert_eq!(meta.context_window(), 128_000);
        assert_eq!(meta.max_output(), 16_384);
    }

    #[test]
    fn catalog_lookup_rejects_unknown_provider_key() {
        let (_tmp, state_dir) = temp_state_dir();
        let mut providers: CatalogIndex = HashMap::new();
        providers.insert(
            "opencode".into(),
            CatalogProvider {
                name: "OpenCode Zen".into(),
                env: vec!["OPENCODE_API_KEY".into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://opencode.ai/zen/v1".into()),
                models: HashMap::from([("gpt-5.1-codex-mini".into(), CatalogModel::default())]),
            },
        );

        let data = CatalogData::from_index(providers, &state_dir);

        assert!(
            data.lookup("unknown-provider", "gpt-5.1-codex-mini")
                .is_err()
        );
    }

    #[test]
    fn catalog_lookup_finds_model_by_opencode_go_key() {
        let (_tmp, state_dir) = temp_state_dir();
        let mut providers: CatalogIndex = HashMap::new();
        providers.insert(
            "opencode-go".into(),
            CatalogProvider {
                name: "OpenCode Go".into(),
                env: vec!["OPENCODE_API_KEY".into()],
                npm: "@ai-sdk/openai-compatible".into(),
                api: Some("https://opencode.ai/zen/go/v1".into()),
                models: HashMap::from([("fast-model".into(), CatalogModel::default())]),
            },
        );

        let data = CatalogData::from_index(providers, &state_dir);

        let (_meta, provider_data) = data.lookup("opencode-go", "fast-model").unwrap();
        assert_eq!(provider_data.slug, "opencode-go");
    }

    #[test]
    fn available_if_warm_returns_false_when_catalog_cold() {
        assert!(!available_if_warm("opencode-go"));
    }
}

pub(crate) mod schema {
    //! Serde types for the models.dev catalog JSON (`/api.json`).

    use std::collections::HashMap;

    use serde::{Deserialize, Serialize};

    pub type CatalogIndex = HashMap<String, CatalogProvider>;

    /// Enough of a [`CatalogProvider`] to tell whether maki serves it,
    /// without building every model row.
    #[derive(Deserialize)]
    pub struct ProviderHead {
        pub npm: String,
        pub api: Option<String>,
    }

    #[derive(Deserialize, Serialize)]
    pub struct CatalogProvider {
        pub name: String,
        #[serde(default)]
        pub env: Vec<String>,
        pub npm: String,
        pub api: Option<String>,
        pub models: HashMap<String, CatalogModel>,
    }

    /// Data types a model supports on input and output (e.g. text, image).
    #[derive(Default, Deserialize, Serialize, Clone)]
    pub struct CatalogModalities {
        #[serde(default)]
        pub input: Vec<String>,
        #[serde(default)]
        pub output: Vec<String>,
    }

    #[derive(Default, Deserialize, Serialize, Clone)]
    pub struct CatalogModel {
        pub limit: Option<CatalogLimits>,
        #[serde(default)]
        pub cost: Option<CatalogCost>,
        #[serde(default)]
        pub provider: Option<CatalogShape>,
        /// `None` where the row omits the flag, so a builtin keeps its spec
        /// default instead of reading an absent field as a published "no".
        pub attachment: Option<bool>,
        pub reasoning: Option<bool>,
        #[serde(default)]
        pub modalities: Option<CatalogModalities>,
    }

    #[derive(Deserialize, Serialize, Clone)]
    pub struct CatalogLimits {
        #[serde(default)]
        pub context: Option<u32>,
        #[serde(default)]
        pub input: Option<u32>,
        #[serde(default)]
        pub output: Option<u32>,
    }

    #[derive(Deserialize, Serialize, Clone)]
    pub struct CatalogCost {
        #[serde(default)]
        pub input: Option<f64>,
        #[serde(default)]
        pub output: Option<f64>,
        #[serde(default)]
        pub cache_read: Option<f64>,
        #[serde(default)]
        pub cache_write: Option<f64>,
    }

    #[derive(Deserialize, Serialize, Clone)]
    pub struct CatalogShape {
        #[serde(default)]
        pub shape: Option<String>,
    }
}
