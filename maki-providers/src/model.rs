//! Model registry with prefix-based lookup and token accounting.
//! Lookup is prefix-based: `claude-sonnet-4-20250514` matches the `claude-sonnet-4` entry,
//! so dated snapshots resolve without registry churn. `context_tokens()` sums input + output
//! + cache reads/writes because the context window limit applies to all of them combined.

use std::any::Any;
use std::ops::AddAssign;
use std::sync::Arc;

use jiff::Timestamp;
use maki_config::ModelPolicy;
use maki_storage::sessions::{
    Effort, MIN_THINKING_BUDGET, StoredTokenUsage, THINKING_ADAPTIVE, THINKING_DEFAULT,
    THINKING_OFF,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tracing::debug;

use crate::ThinkingConfig;
use crate::model_registry;
use crate::providers::catalog::{self, CatalogMeta};
use crate::providers::{anthropic, custom, plugin};
use crate::spec::{ProviderRegistry, ProviderSpec};
use crate::types::{
    EffortDialect, FALLBACK_MAX_THINKING_BUDGET, ThinkingFallback, dialect, thinks_by_default,
};
pub use maki_config::providers::ModelTier;
use maki_config::providers::{
    ProviderDef, ProvidersConfig, ThinkingFields, base_url_override, builtin_provider,
    is_local_endpoint,
};
use url::Url;

const PER_MILLION: f64 = 1_000_000.0;
const SECS_PER_MINUTE: u64 = 60;
const SECS_PER_HOUR: u64 = 3600;
pub const FACT_SOURCE_CONFIG: &str = "config";
pub const FACT_SOURCE_DISCOVERY: &str = "discovery";
pub const FACT_SOURCE_TABLE: &str = "table";
pub const FACT_SOURCE_LIKE: &str = "like";
pub const FACT_SOURCE_CATALOG: &str = "catalog";
pub const FACT_SOURCE_DEFAULT: &str = "default";
pub const FACT_SOURCE_SESSION: &str = "session";

#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("model must be in 'provider/model' format (e.g. anthropic/claude-sonnet-4-20250514)")]
    InvalidFormat,
    #[error("unsupported provider '{0}'")]
    UnsupportedProvider(String),
    #[error("no allowed model for {0}/{1}")]
    NoAllowedModel(String, ModelTier),
    #[error("no default model for {0}/{1}")]
    NoDefault(String, ModelTier),
    #[error("model '{0}' is not allowed by provider model policy")]
    NotAllowed(String),
}

/// Also the shape of a rate in `models/<slug>.toml`. None of the four rates may
/// ever gain a `#[serde(default)]`: a curated row that forgets one has to fail
/// loudly instead of quietly billing the user zero.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct ModelPricing {
    pub input: f64,
    pub output: f64,
    pub cache_write: f64,
    pub cache_read: f64,
    /// Anthropic fast mode charges a premium that differs per model. `None`
    /// means the model has no fast tier, so asking for fast mode quietly falls
    /// back to standard rates instead of overcharging.
    #[serde(default)]
    pub fast: Option<FastPricing>,
}

/// Metadata discovered at runtime from a provider's `/models` endpoint.
/// All fields optional -- most providers only return an ID.
///
/// `Deserialize` is what a `list_models` hook in a Lua plugin answers with, so
/// the shape a plugin may state is this one minus [`Self::provider_info`],
/// which is a stash only the Rust provider that filled it can read back. Every
/// optional field defaults, so an omitted one stays distinguishable from a
/// published negative. `Serialize` is the same shape going the other way, so a
/// golden records every field there is rather than a hand-picked few.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ModelInfo {
    pub id: String,
    #[serde(default)]
    pub context_window: Option<u32>,
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    pub pricing: Option<ModelPricing>,
    #[serde(default)]
    pub supports_thinking: Option<bool>,
    #[serde(default)]
    pub supports_vision: Option<bool>,
    #[serde(default)]
    pub tier: Option<ModelTier>,
    /// Store of additional metadata from the provider.
    #[serde(skip)]
    pub provider_info: Option<Arc<dyn Any + Send + Sync>>,
    /// Opaque JSON a declaration's `list_models` attaches to the row, handed
    /// back to its `build_body` on every request for the model
    /// (`opts.model_info` in Lua). Never serialized, like
    /// [`Self::provider_info`]: the listing goldens predate it, so the request
    /// bodies of a discovery run are what pin it.
    #[serde(default, skip_serializing)]
    pub extra: Option<Value>,
    /// What the model says about effort, refining its declared dialect (see
    /// [`ModelEffort::refine`]). Never serialized, for the reason
    /// [`Self::extra`] is not.
    #[serde(default, skip_serializing)]
    pub effort: Option<ModelEffort>,
}

/// Effort levels and off switch, declared under `openai.thinking` or listed by
/// discovery. The codec folds them into the declared dialect first, so the
/// effort snaps once, against the result. Decoding goes through
/// [`Self::known_levels`], the one place a level maki has no name for is
/// dropped.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelEffort {
    /// Ascending. Empty inherits the declared levels, since a model that
    /// named none, or only unknown ones, said nothing usable.
    #[serde(default, deserialize_with = "known_efforts")]
    pub supported: Vec<Effort>,
    /// `true` sends [`dialect::OFF`] for Off, `false` sends nothing, and
    /// absent keeps what the declared dialect does.
    #[serde(default)]
    pub send_off: Option<bool>,
}

impl ModelEffort {
    /// The declared dialect as this model speaks it. `adaptive` stays the
    /// declaration's: a model lists levels, not a default.
    pub fn refine<'a>(&'a self, declared: &EffortDialect<'a>) -> EffortDialect<'a> {
        EffortDialect {
            name: None,
            supported: match self.supported.as_slice() {
                [] => declared.supported,
                listed => listed,
            },
            adaptive: declared.adaptive,
            off: match self.send_off {
                Some(true) => Some(dialect::OFF),
                Some(false) => None,
                None => declared.off,
            },
        }
    }

    /// What [`Self::supported`] keeps of the names a provider listed.
    pub(crate) fn known_levels(listed: &[Value]) -> Vec<Effort> {
        let mut efforts: Vec<Effort> = listed
            .iter()
            .filter_map(|raw| {
                let known = raw.as_str().and_then(|name| name.parse().ok());
                if known.is_none() {
                    debug!(effort = %raw, "dropping an effort level maki has no name for");
                }
                known
            })
            .collect();
        efforts.sort_unstable();
        efforts
    }
}

fn known_efforts<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Effort>, D::Error> {
    Ok(ModelEffort::known_levels(&Vec::<Value>::deserialize(
        deserializer,
    )?))
}

impl ModelInfo {
    pub fn id_only(id: String) -> Self {
        Self {
            id,
            ..Self::default()
        }
    }
}

/// Cache rates are missing on purpose: Anthropic derives them from `input` with
/// the same multipliers it uses for standard pricing, so storing them would just
/// invite the two copies to drift apart.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct FastPricing {
    pub input: f64,
    pub output: f64,
}

impl ModelPricing {
    /// Rates in USD per 1M tokens, with no fast tier and no subsidy -- the shape of
    /// every static catalog entry. `const` so provider catalogs can call it;
    /// it also spares each entry from spelling out fields it never sets.
    pub const fn per_million(input: f64, output: f64, cache_write: f64, cache_read: f64) -> Self {
        Self {
            input,
            output,
            cache_write,
            cache_read,
            fast: None,
        }
    }

    pub const ZERO: Self = Self {
        input: 0.0,
        output: 0.0,
        cache_write: 0.0,
        cache_read: 0.0,
        fast: None,
    };

    pub fn is_zero(&self) -> bool {
        self.input == 0.0 && self.output == 0.0 && self.cache_write == 0.0 && self.cache_read == 0.0
    }

    /// Whether replaying a cached prefix costs less than sending it fresh, the
    /// only reason a compaction forks. An unpriced model counts as yes: it
    /// bills nothing either way, and the fork still keeps the session's own
    /// model writing the summary.
    pub fn discounts_cached_input(&self) -> bool {
        self.is_zero() || self.cache_read < self.input
    }

    /// Cache multipliers Anthropic applies on top of the base input rate.
    const CACHE_WRITE_MULTIPLIER: f64 = 1.25;
    const CACHE_READ_MULTIPLIER: f64 = 0.10;

    /// Fast mode only ever quotes two rates, so its cache rates come off its own
    /// input rate rather than the standard one they no longer relate to.
    fn rates(&self, fast: bool) -> (f64, f64, f64, f64) {
        match &self.fast {
            Some(f) if fast => (
                f.input,
                f.output,
                f.input * Self::CACHE_WRITE_MULTIPLIER,
                f.input * Self::CACHE_READ_MULTIPLIER,
            ),
            _ => (self.input, self.output, self.cache_write, self.cache_read),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelFamily {
    Claude,
    Generic,
    Gemini,
    Glm,
    Gpt,
    Synthetic,
}

/// One model as a declaration states it, whoever declared it: a curated row
/// of `models/<slug>.toml` (see [`crate::manifest`]), a row of a plugin's
/// `models` table, or a `providers.toml` model. Keyed by prefix, see
/// [`lookup_entry`].
///
/// `Deserialize` is the plugin surface, decoded straight off the Lua table, so
/// its defaults are the ones a plugin author is promised. A curated file
/// states every field it has instead. `Serialize` mirrors `Deserialize` field
/// for field, defaults included, so a declared row survives a round trip.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelEntry {
    /// Every id this row answers for. `prefixes[0]` is the canonical id,
    /// used wherever a concrete model has to be named.
    pub prefixes: Vec<String>,
    #[serde(default)]
    pub tier: ModelTier,
    #[serde(default)]
    pub supports_tool_examples: Option<bool>,
    #[serde(default)]
    pub supports_thinking: Option<bool>,
    #[serde(default)]
    pub requires_thinking: bool,
    /// Gates vision-only tools (`view_image`) and image blocks at request time.
    #[serde(default)]
    pub supports_vision: Option<bool>,
    /// Whether the model can load deferred tools (see
    /// [`Model::supports_deferred_tools`]). `None` is unknown: a no on a
    /// built-in endpoint, a yes on one the user declared capable.
    #[serde(default)]
    pub supports_deferred_tools: Option<bool>,
    /// `None` when the provider never published one. A plugin row that leaves
    /// it out takes its provider's, see [`crate::plugin::ProviderDecl`].
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    /// `None` for a `providers.toml` model that leaves it to discovery. A
    /// plugin row that leaves it out takes its provider's.
    #[serde(default)]
    pub context_window: Option<u32>,
    #[serde(default)]
    pub pricing: Option<ModelPricing>,
    #[serde(default)]
    pub thinking_fields: Option<ThinkingFields>,
    /// `None` speaks the family of the spec the row is served through.
    #[serde(default)]
    pub family: Option<ModelFamily>,
    /// The model its tier resolves to when nothing else picked one.
    #[serde(default)]
    pub default: bool,
    /// `<slug>/<model>` this row is a copy of, see [`ModelEntry::inherit_like`].
    #[serde(default)]
    pub like: Option<String>,
}

/// What `like` lends: how a model behaves, which holds wherever it is served.
/// Limits, price and thinking describe one deployment and the wire it speaks,
/// so they stay with the row that borrows.
#[derive(Debug)]
pub(crate) struct Capabilities {
    pub(crate) family: ModelFamily,
    pub(crate) supports_vision: Option<bool>,
    pub(crate) supports_tool_examples: Option<bool>,
}

impl Capabilities {
    /// The row `spec` uses for `model_id`, without following that row's own
    /// `like`, so no chain of them can loop.
    pub(crate) fn of(spec: &ProviderSpec, model_id: &str) -> Option<Self> {
        let entry = lookup_entry(spec.models(), model_id)?;
        Some(Self {
            family: entry.family.unwrap_or(spec.family),
            supports_vision: entry.supports_vision,
            supports_tool_examples: entry.supports_tool_examples,
        })
    }

    /// `target` is `<slug>/<model>` on any provider [`ProviderRegistry::get`]
    /// knows.
    pub(crate) fn like(target: &str) -> Option<Self> {
        let (slug, model_id) = target.split_once('/')?;
        Self::of(ProviderRegistry::get(slug)?, model_id)
    }
}

impl ModelEntry {
    /// Fills the capabilities this row leaves out from the row its `like`
    /// names. False when `like` names no row Maki knows.
    pub(crate) fn inherit_like(&mut self) -> bool {
        let Some(target) = &self.like else {
            return true;
        };
        let Some(borrowed) = Capabilities::like(target) else {
            return false;
        };
        self.family = self.family.or(Some(borrowed.family));
        self.supports_vision = self.supports_vision.or(borrowed.supports_vision);
        self.supports_tool_examples = self
            .supports_tool_examples
            .or(borrowed.supports_tool_examples);
        true
    }

    #[cfg(test)]
    pub(crate) fn canonical_id(&self) -> Option<&str> {
        self.prefixes.first().map(String::as_str)
    }

    /// The row as the model `id`, served through `base`. A limit the row
    /// leaves out is the base's fallback, while an unstated flag stays
    /// unstated, so discovery and the spec still get to answer it.
    pub(crate) fn to_model(&self, slug: &str, base: &ProviderSpec, id: String) -> Model {
        Model {
            id,
            provider: Arc::from(slug),
            tier: self.tier,
            family: self.family.unwrap_or(base.family),
            supports_tool_examples_override: self.supports_tool_examples,
            thinking_override: ThinkingSupport::from_flags(
                self.supports_thinking,
                self.requires_thinking,
            ),
            supports_vision_override: self.supports_vision,
            supports_fast_override: None,
            pricing: self.pricing.clone().unwrap_or_default(),
            subsidised_by: None,
            discovered_free: false,
            max_output_tokens: self.max_output_tokens.or(base.fallback_max_output),
            turn_output_tokens: None,
            context_window: self.context_window.unwrap_or(base.fallback_context_window),
            thinking_fields: self.thinking_fields.clone().map(Box::new),
            sources: FactSources::default(),
        }
    }
}

/// Longest matching prefix wins, so `glm-5-code` outranks `glm-5` for
/// `glm-5-code-plus` however the rows happen to be ordered.
pub(crate) fn lookup_entry<'a>(
    entries: &'a [ModelEntry],
    model_id: &str,
) -> Option<&'a ModelEntry> {
    entries
        .iter()
        .flat_map(|entry| entry.prefixes.iter().map(move |prefix| (prefix, entry)))
        .filter(|(prefix, _)| model_id.starts_with(prefix.as_str()))
        .max_by_key(|(prefix, _)| prefix.len())
        .map(|(_, entry)| entry)
}

const SNAPSHOT_DATE_DIGITS: usize = 8;

/// A provider pins a release by stamping a date on an id it already ships,
/// either `claude-sonnet-4-5-20250929` or `gpt-5.4-2026-03-11`. Both are the
/// same model as the row they extend, unlike a version bump such as
/// `claude-opus-5-2`, and the digit count is what tells the two apart.
fn is_snapshot_suffix(suffix: &str) -> bool {
    let Some(date) = suffix.strip_prefix('-') else {
        return false;
    };
    date.bytes().all(|b| b.is_ascii_digit() || b == b'-')
        && date.bytes().filter(u8::is_ascii_digit).count() == SNAPSHOT_DATE_DIGITS
}

/// Whether a curated row names *this* model rather than merely sharing a prefix
/// with it. [`lookup_entry`] matches by prefix so dated snapshots resolve to
/// their base row, which also means an uncurated `glm-5.5` rides whichever
/// `glm-` row the provider tabulated as its fallback.
fn names_exactly(entry: &ModelEntry, model_id: &str) -> bool {
    entry.prefixes.iter().any(|prefix| {
        model_id
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || is_snapshot_suffix(rest))
    })
}

/// Everything that can describe one model, ranked by how sure it is to be about
/// that model and not its neighbour.
struct ModelSources<'a> {
    /// The curated row [`lookup_entry`] reached, exact or not.
    entry: Option<&'a ModelEntry>,
    /// What the row named by `entry`'s `like` lends, for whatever `entry`
    /// leaves out.
    like: Option<Capabilities>,
    /// `entry` names this id. Such a row was checked against the provider's own
    /// pricing page, so nothing outranks it but live discovery. A row reached
    /// by prefix is still the right family and a usable guess at the rest, but
    /// nobody ever checked it against the id we were handed.
    exact: bool,
    /// models.dev, which lists releases our tables have not caught up to. Read
    /// only when already warm, so this is `None` on a cold start.
    catalog: Option<CatalogMeta>,
}

impl<'a> ModelSources<'a> {
    fn resolve(spec: &'a ProviderSpec, model_id: &str) -> Self {
        let entry = lookup_entry(spec.models(), model_id);
        let exact = entry.is_some_and(|entry| names_exactly(entry, model_id));
        let catalog_slug = plugin::base_spec(spec.slug).map_or(spec.slug, |base| base.slug);
        Self {
            entry,
            like: entry
                .and_then(|entry| entry.like.as_deref())
                .and_then(Capabilities::like),
            exact,
            // An exact row is the authority on what it states, but one that
            // omits pricing hands that field to the catalog, so a model the
            // provider has not priced yet still picks up the rate the day
            // models.dev lists it.
            catalog: ((!exact) || entry.is_some_and(|e| e.pricing.is_none()))
                .then(|| catalog::model_meta_if_available(catalog_slug, model_id))
                .flatten(),
        }
    }

    /// Exact row, then the catalog, then the same row as a mere relative, so
    /// the last rung only ever answers when the first was skipped.
    fn pick<T>(
        &self,
        from_entry: impl Fn(&ModelEntry) -> Option<T>,
        from_catalog: impl Fn(&CatalogMeta) -> Option<T>,
    ) -> Option<(T, FactSource)> {
        let from_table = |entry: &ModelEntry| Some((from_entry(entry)?, FactSource::Table));
        self.entry
            .filter(|_| self.exact)
            .and_then(from_table)
            .or_else(|| Some((from_catalog(self.catalog.as_ref()?)?, FactSource::Catalog)))
            .or_else(|| self.entry.and_then(from_table))
    }
}

impl ModelFamily {
    pub fn supports_tool_examples(self) -> bool {
        match self {
            ModelFamily::Claude | ModelFamily::Gpt | ModelFamily::Synthetic => true,
            ModelFamily::Generic | ModelFamily::Gemini | ModelFamily::Glm => false,
        }
    }

    /// Fallback for models missing from the static tables; per-model truth
    /// lives in `ModelEntry::supports_vision`.
    pub fn supports_vision(self) -> bool {
        matches!(self, Self::Claude | Self::Gpt | Self::Gemini)
    }
}

const FAST_PROVIDER: &str = "anthropic";

/// Who vouches that an endpoint loads deferred tools.
#[derive(Debug, PartialEq, Eq)]
enum DeferralEndpoint {
    Unsupported,
    /// A built-in provider at its own URL. Only models its table marks
    /// capable defer, since a wrong yes is a 400 on every request.
    Builtin,
    /// The user said so in `providers.toml`, so only a curated no outranks it.
    Declared,
}

/// `configured_url` is a base URL the user set. A built-in's capability
/// belongs to its own host: a proxy in front of it may not pass
/// `tool_reference` blocks, so it has to be declared.
fn deferral_endpoint(
    slug: &str,
    def: Option<&ProviderDef>,
    configured_url: Option<&str>,
) -> DeferralEndpoint {
    match def.and_then(|def| def.supports_deferred_tools) {
        Some(true) => return DeferralEndpoint::Declared,
        Some(false) => return DeferralEndpoint::Unsupported,
        None => {}
    }
    let builtin = ProviderRegistry::get(slug).is_some_and(|spec| spec.supports_deferred_tools);
    let host = |url: &str| Url::parse(url).ok()?.host_str().map(str::to_owned);
    let rerouted = configured_url.is_some_and(|configured| {
        builtin_provider(slug).is_none_or(|b| host(configured) != host(b.default_base_url))
    });
    if builtin && !rerouted {
        DeferralEndpoint::Builtin
    } else {
        DeferralEndpoint::Unsupported
    }
}

/// The thinking keys a `providers.toml` entry may lend a builtin local model
/// (see [`maki_config::providers::is_local_endpoint`]). Base URL and protocol
/// are read by `LocalEndpoint` itself, so this reads only the thinking keys
/// and leaves auth wiring alone.
fn local_thinking_overlay(
    slug: &str,
    model_id: &str,
) -> (Option<ThinkingSupport>, Option<Box<ThinkingFields>>) {
    if !maki_config::providers::is_local_endpoint(slug) {
        return (None, None);
    }
    let config = maki_config::providers::ProvidersConfig::load();
    let Some(declared) = config
        .get(slug)
        .and_then(|def| def.models.iter().find(|m| m.id == model_id))
    else {
        return (None, None);
    };
    let supports = declared
        .supports_thinking
        // Spelling out how a model thinks is as good as saying that it does.
        // Otherwise the ollama spec answers "no", every request is clamped
        // back to off, and the fragments the user wrote are dead weight.
        .or_else(|| declared.thinking_fields.is_some().then_some(true));
    (
        ThinkingSupport::from_flags(supports, declared.requires_thinking.unwrap_or(false)),
        declared.thinking_fields.clone().map(Box::new),
    )
}

/// The window a `providers.toml` row states for this model. A local endpoint
/// ignores the row. An Aperture model reads its per-model override, then its
/// upstream's, which is the window for that whole upstream.
fn stated_model_window(slug: &str, model_id: &str) -> Option<u32> {
    if is_local_endpoint(slug) {
        return None;
    }
    let config = ProvidersConfig::load_or_default();
    let def = config.get(slug)?;
    if slug == crate::providers::aperture::SLUG {
        let (upstream, id) = model_id.split_once('/')?;
        let over = def.overrides.get(upstream)?;
        return over
            .models
            .get(id)
            .and_then(|fields| fields.context_window)
            .or(over.default.context_window);
    }
    def.models
        .iter()
        .find(|row| row.id == model_id)?
        .context_window
}

/// The provider's ceiling when it states one, otherwise the global ceiling.
fn context_ceiling_for(slug: &str) -> Option<u32> {
    let config = ProvidersConfig::load_or_default();
    config
        .get(slug)
        .and_then(|def| def.context_window)
        .or_else(maki_config::context_ceiling)
}

/// `Required` marks APIs that reject requests with thinking disabled;
/// [`crate::RequestOptions::clamped`] raises `Off` to minimal effort for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingSupport {
    No,
    Yes,
    Required,
}

impl ThinkingSupport {
    /// `requires` wins: an API that rejects thinking-off requests
    /// necessarily supports thinking.
    pub fn from_flags(supports: Option<bool>, requires: bool) -> Option<Self> {
        match (requires, supports) {
            (true, _) => Some(Self::Required),
            (false, Some(true)) => Some(Self::Yes),
            (false, Some(false)) => Some(Self::No),
            (false, None) => None,
        }
    }
}

/// One row of the thinking ladder: a value this model accepts, and what it
/// costs here. Frontends render the ladder from this instead of keeping their
/// own copy of the levels.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ThinkingOption {
    pub name: &'static str,
    /// The budget maki would send for this row, already floored and capped.
    /// Absent on rows that are not a token budget.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u32>,
    /// The row this one goes out as. A level the model does not take is
    /// sent as its nearest neighbour, and the picker shows which.
    pub sends: &'static str,
}

/// Where a resolved fact came from. [`FactSource::as_str`] is what
/// `maki.model.info` reports, one of the `FACT_SOURCE_*` strings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FactSource {
    /// `providers.toml`: a model row or an Aperture override.
    Config,
    /// The provider's live model list, Aperture's published limits included.
    Discovery,
    /// A curated or plugin row for this model, or the upstream row an Aperture
    /// id names.
    Table,
    /// The row a `like` names.
    Like,
    /// models.dev.
    Catalog,
    /// Nothing described this model, so a provider or family default applies.
    #[default]
    Default,
    /// The session's own cap, set with `/context`.
    Session,
}

impl FactSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Config => FACT_SOURCE_CONFIG,
            Self::Discovery => FACT_SOURCE_DISCOVERY,
            Self::Table => FACT_SOURCE_TABLE,
            Self::Like => FACT_SOURCE_LIKE,
            Self::Catalog => FACT_SOURCE_CATALOG,
            Self::Default => FACT_SOURCE_DEFAULT,
            Self::Session => FACT_SOURCE_SESSION,
        }
    }
}

/// Recorded wherever a fact is decided, so an explanation reads the same
/// decision the request uses.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FactSources {
    pub context_window: FactSource,
    pub max_output_tokens: FactSource,
    pub pricing: FactSource,
    /// Who set [`Model::thinking_override`]. Read only while it is set.
    pub thinking: FactSource,
    /// Who set [`Model::supports_vision_override`]. Read only while it is set.
    pub vision: FactSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastSupport {
    Pending,
    Supported,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Model {
    pub id: String,
    pub provider: Arc<str>,
    pub tier: ModelTier,
    pub family: ModelFamily,
    pub supports_tool_examples_override: Option<bool>,
    /// Resolved thinking support, used by gateway providers (e.g. Aperture)
    /// that stream through a native provider chosen at runtime. `None` falls
    /// back to discovery, then the provider spec.
    pub thinking_override: Option<ThinkingSupport>,
    pub supports_vision_override: Option<bool>,
    pub supports_fast_override: Option<FastSupport>,
    pub pricing: ModelPricing,
    /// Set when this route to the model is prepaid via a flat subscription
    /// (e.g. Claude Max through cliproxy), so the billed cost is always `$0`
    /// even though [`Self::pricing`] still reflects the provider's published
    /// list price. Holds the subscription's display name (e.g. `"Max"`),
    /// shown next to the list-price reference. It lives on the model rather
    /// than the rate table because it describes the route to the provider,
    /// not a per-token rate. `Arc<str>` so the status bar can clone the name
    /// into its per-frame stats without allocating a fresh string.
    pub subsidised_by: Option<Arc<str>>,
    /// Discovery reported an explicit all-zero price. Distinct from a zero
    /// `pricing`, which also covers "no price is known".
    pub discovered_free: bool,
    /// What the model declares it can generate, `None` when unknown (see
    /// [`ProviderSpec::fallback_max_output`]). Stays the same across requests,
    /// because [`Self::max_thinking_budget`] scales effort levels off it.
    pub max_output_tokens: Option<u32>,
    /// What this one request may generate, when a caller trimmed the cap to a
    /// turn budget. `None` leaves the declared cap standing.
    pub turn_output_tokens: Option<u32>,
    pub context_window: u32,
    pub thinking_fields: Option<Box<ThinkingFields>>,
    pub sources: FactSources,
}

impl Model {
    /// Authored fields only describe picker choices when the selected request
    /// path consumes them. Native bases may select different endpoint formats.
    pub(crate) fn effective_thinking_fields(&self) -> Option<(&ThinkingFields, ThinkingFallback)> {
        let fields = self.thinking_fields.as_deref()?;
        let fallback = ProviderRegistry::get(&self.provider)
            .map_or(Some(ThinkingFallback::None), |spec| {
                (spec.thinking_fields_fallback)(self)
            })?;
        Some((fields, fallback))
    }

    /// Rates and limits come from the most specific source that names this
    /// model: live discovery, then [`ModelSources`], then provider defaults.
    /// Family and tier are about which dialect a model speaks and what role it
    /// plays, which a relative answers just as well, so they read the curated
    /// row whether or not it was an exact match.
    fn from_base(base: &ProviderSpec, slug: &str, model_id: &str) -> Self {
        let sources = ModelSources::resolve(base, model_id);
        let entry = sources.entry;
        let spec = format!("{slug}/{model_id}");
        // Discovery keys `known_models` by the builtin slug, so a dynamic or
        // custom slug reads positional tiers and metadata through its base.
        let discovered = model_registry::discovered(base.slug, model_id);
        let discovered = discovered.as_ref();
        let tier = model_registry::tier_for(&spec, base.slug, entry.map(|e| e.tier));
        let like = sources.like.as_ref();
        let family = entry
            .and_then(|entry| entry.family)
            .or(like.map(|like| like.family))
            .unwrap_or(base.family);
        let discovered_pricing = discovered.and_then(|info| info.pricing.as_ref());
        let (pricing, pricing_source) = discovered_pricing
            .map(|pricing| (pricing.clone(), FactSource::Discovery))
            .or_else(|| sources.pick(|entry| entry.pricing.clone(), |meta| meta.pricing.clone()))
            .unwrap_or_default();
        let (max_output_tokens, max_output_source) = discovered
            .and_then(|info| info.max_output_tokens)
            .map(|tokens| (tokens, FactSource::Discovery))
            .or_else(|| sources.pick(|entry| entry.max_output_tokens, |meta| meta.output))
            .map_or(
                (base.fallback_max_output, FactSource::Default),
                |(tokens, source)| (Some(tokens), source),
            );
        let (context_window, context_source) = discovered
            .and_then(|info| info.context_window)
            .map(|tokens| (tokens, FactSource::Discovery))
            .or_else(|| {
                anthropic::shared::long_context_window(model_id)
                    .map(|tokens| (tokens, FactSource::Default))
            })
            .or_else(|| sources.pick(|entry| entry.context_window, |meta| meta.context))
            .unwrap_or((base.fallback_context_window, FactSource::Default));
        let (overlay_thinking, overlay_fields) = local_thinking_overlay(slug, model_id);
        // Curated files never set these, only a plugin's rows do.
        let (thinking_override, thinking_source) = match overlay_thinking {
            Some(thinking) => (Some(thinking), FactSource::Config),
            None => (
                entry.and_then(|e| {
                    ThinkingSupport::from_flags(e.supports_thinking, e.requires_thinking)
                }),
                FactSource::Table,
            ),
        };
        let thinking_fields =
            overlay_fields.or_else(|| entry.and_then(|e| e.thinking_fields.clone().map(Box::new)));
        let mut model = Self {
            id: model_id.to_string(),
            provider: Arc::from(slug),
            tier,
            family,
            supports_tool_examples_override: entry
                .and_then(|e| e.supports_tool_examples)
                .or_else(|| like.and_then(|like| like.supports_tool_examples)),
            thinking_override,
            supports_vision_override: None,
            supports_fast_override: None,
            pricing,
            subsidised_by: None,
            discovered_free: discovered_pricing.is_some_and(ModelPricing::is_zero),
            max_output_tokens,
            turn_output_tokens: None,
            context_window,
            thinking_fields,
            sources: FactSources {
                context_window: context_source,
                max_output_tokens: max_output_source,
                pricing: pricing_source,
                thinking: thinking_source,
                vision: FactSource::Default,
            },
        };
        model.apply_configured_context();
        model
    }

    /// Build a `Model` from a models.dev catalogue sub-provider (nvidia,
    /// fireworks, groq, ...). The slug is the catalogue sub-provider key, not a
    /// builtin; metadata is read once from the models.dev catalog and cached on
    /// the `Model` so `supports_thinking`/`supports_vision` do not need a live
    /// catalog lookup.
    fn from_catalog(slug: &str, model_id: &str, meta: CatalogMeta) -> Self {
        let (context_window, max_output_tokens) = (meta.context_window(), meta.max_output());
        let pricing_source = if meta.pricing.is_some() {
            FactSource::Catalog
        } else {
            FactSource::Default
        };
        let mut model = Self {
            id: model_id.to_string(),
            provider: Arc::from(slug),
            tier: ModelTier::Medium,
            family: ModelFamily::Generic,
            supports_tool_examples_override: None,
            thinking_override: ThinkingSupport::from_flags(meta.supports_thinking, false),
            supports_vision_override: meta.supports_vision,
            supports_fast_override: None,
            pricing: meta.pricing.unwrap_or_default(),
            subsidised_by: None,
            discovered_free: false,
            max_output_tokens: Some(max_output_tokens),
            turn_output_tokens: None,
            context_window,
            thinking_fields: None,
            sources: FactSources {
                context_window: FactSource::Catalog,
                max_output_tokens: FactSource::Catalog,
                pricing: pricing_source,
                thinking: FactSource::Catalog,
                vision: FactSource::Catalog,
            },
        };
        model.apply_configured_context();
        model
    }

    pub fn supports_thinking(&self) -> bool {
        self.thinking_with_source().0
    }

    /// [`Self::supports_thinking`], and what decided it.
    pub fn thinking_with_source(&self) -> (bool, FactSource) {
        if let Some(thinking) = self.thinking_override {
            return (thinking != ThinkingSupport::No, self.sources.thinking);
        }
        // Discovery keys `known_models` by the builtin slug; resolve dynamic
        // and custom slugs through their base spec before looking up.
        let Some(spec) = ProviderRegistry::for_slug(&self.provider) else {
            return (false, FactSource::Default);
        };
        model_registry::discovered(spec.slug, &self.id)
            .and_then(|d| d.supports_thinking)
            .map(|thinking| (thinking, FactSource::Discovery))
            .or_else(|| {
                let thinking = ModelSources::resolve(spec, &self.id)
                    .catalog?
                    .supports_thinking?;
                Some((thinking, FactSource::Catalog))
            })
            .unwrap_or((spec.supports_thinking, FactSource::Default))
    }

    /// A model that spells its own `off` keeps it: the id rule only covers an
    /// `off` that would go out as nothing.
    pub fn requires_thinking(&self) -> bool {
        self.thinking_override == Some(ThinkingSupport::Required)
            || (thinks_by_default(&self.id)
                && self
                    .effective_thinking_fields()
                    .is_none_or(|(fields, _)| fields.off.is_none()))
    }

    /// Discovery files its rows under the builtin slug, so a slug that
    /// borrows a native row still finds them.
    pub(crate) fn discovered_effort(&self) -> Option<ModelEffort> {
        let spec = ProviderRegistry::for_slug(&self.provider)?;
        model_registry::discovered(spec.slug, &self.id)?.effort
    }

    /// The level `adaptive` is sent as for this model, or `None` where the
    /// API picks the depth itself. Such a level is all `adaptive` is here, so
    /// the ladder leaves the row out.
    pub fn adaptive_effort(&self) -> Option<Effort> {
        self.thinking_sent(ThinkingConfig::Adaptive).level()
    }

    /// What the request carries for `choice`. Every provider answers on its
    /// spec row. A `providers.toml` slug borrows a native row for its
    /// protocol but not its dialect, so its codec sends the choice as it is.
    /// An id only models.dev knows goes by the wire it is served on.
    pub(crate) fn thinking_sent(&self, choice: ThinkingConfig) -> ThinkingConfig {
        match ProviderRegistry::get(&self.provider) {
            Some(spec) => (spec.sends_thinking)(self, choice),
            None if custom::is_declared(&self.provider) => choice,
            None => catalog::sends_if_available(&self.provider, choice),
        }
    }

    /// What a request that leaves the reasoning field out means on this
    /// model's endpoint: no thinking at all, or the provider's own level. A
    /// slug that borrows a native row answers through it, since the wire it
    /// sends is that row's.
    pub(crate) fn omission_is_off(&self) -> bool {
        ProviderRegistry::for_slug(&self.provider).is_some_and(|spec| spec.omission_is_off)
    }

    /// Vision support, most specific first: per-model override, discovery,
    /// [`ModelSources`], the family default. Checked here under the model's own
    /// slug too, since a custom slug can be discovered after its `Model` is built.
    pub fn supports_vision(&self) -> bool {
        self.vision_with_source().0
    }

    /// [`Self::supports_vision`], and what decided it.
    pub fn vision_with_source(&self) -> (bool, FactSource) {
        if let Some(vision) = self.supports_vision_override {
            return (vision, self.sources.vision);
        }
        let discovered = |slug: &str| {
            model_registry::discovered(slug, &self.id)
                .and_then(|d| d.supports_vision)
                .map(|vision| (vision, FactSource::Discovery))
        };
        let family_default = (self.family.supports_vision(), FactSource::Default);
        if let Some(found) = discovered(&self.provider) {
            return found;
        }
        let Some(spec) = ProviderRegistry::for_slug(&self.provider) else {
            return family_default;
        };
        discovered(spec.slug)
            .or_else(|| {
                let sources = ModelSources::resolve(spec, &self.id);
                sources
                    .pick(|entry| entry.supports_vision, |meta| meta.supports_vision)
                    .or_else(|| Some((sources.like.as_ref()?.supports_vision?, FactSource::Like)))
            })
            .unwrap_or(family_default)
    }

    pub fn supports_tool_examples(&self) -> bool {
        self.supports_tool_examples_override
            .unwrap_or_else(|| self.family.supports_tool_examples())
    }

    /// The `max_tokens` this request should carry.
    ///
    /// The turn budget is clamped on read rather than where it is set, because
    /// providers that resolve limits per request (catalog, opencode) rewrite
    /// `max_output_tokens` on the way out, long after the budget was sized.
    /// Doing it here means such a provider only has to report the cap it knows,
    /// and cannot send a budget its endpoint never offered by forgetting to
    /// re-apply the trim.
    pub fn output_tokens(&self) -> Option<u32> {
        [self.turn_output_tokens, self.max_output_tokens]
            .into_iter()
            .flatten()
            .min()
    }

    /// Half the *declared* output window, which is what an effort level is a
    /// percentage of. `None` when the window is unknown: callers must then let
    /// budgets through unclamped. Providers cap further only where the API
    /// documents a hard limit (currently just Google).
    ///
    /// Blind to the turn budget on purpose. A turn budget is what one request
    /// may spend, not what the model can do, so resolving `high` against it
    /// would redefine `high` rather than bound it. [`Self::thinking_ceiling`]
    /// does the bounding.
    pub fn max_thinking_budget(&self) -> Option<u32> {
        self.max_output_tokens
            .map(|n| (n / 2).max(MIN_THINKING_BUDGET))
    }

    /// Named thinking choices, cheapest first. Explicit wire-level names take
    /// precedence over the generic budget ladder and carry no invented token
    /// counts. Empty exactly when the model has no thinking support. A level
    /// the model does not take stays listed, because the session keeps it as
    /// a ceiling for subagents, which may run on a model that does take it.
    pub fn thinking_options(&self) -> Vec<ThinkingOption> {
        if !self.supports_thinking() {
            return Vec::new();
        }
        let declared = self
            .effective_thinking_fields()
            .map(|(fields, _)| fields)
            .filter(|fields| !fields.levels.is_empty() || fields.adaptive.is_some());
        let max = self
            .max_thinking_budget()
            .unwrap_or(FALLBACK_MAX_THINKING_BUDGET);
        (!self.requires_thinking())
            .then_some(THINKING_OFF)
            .into_iter()
            .chain(
                (ThinkingConfig::Adaptive.shown(self) == ThinkingConfig::Adaptive)
                    .then_some(THINKING_ADAPTIVE),
            )
            .chain(
                // A wire that reads a missing reasoning field as no thinking
                // sends `default` as `adaptive`, so listing the two would offer
                // the same request twice.
                (!self.omission_is_off()).then_some(THINKING_DEFAULT),
            )
            .map(|name| ThinkingOption {
                name,
                tokens: None,
                sends: name,
            })
            .chain(
                Effort::ALL
                    .into_iter()
                    .filter(|level| declared.is_none_or(|fields| fields.levels.contains_key(level)))
                    .map(|level| ThinkingOption {
                        name: level.as_str(),
                        tokens: declared.is_none().then(|| level.budget(max)),
                        sends: ThinkingConfig::Effort(level)
                            .shown(self)
                            .level()
                            .unwrap_or(level)
                            .as_str(),
                    }),
            )
            .collect()
    }

    /// This model carrying one request's output budget, leaving the declared
    /// cap to say what the model can do.
    pub fn with_turn_output(&self, budget: u32) -> Self {
        Self {
            turn_output_tokens: Some(budget),
            ..self.clone()
        }
    }

    /// Ceiling for the thinking one *request* may ask for: half the
    /// `max_tokens` it carries, so the answer always has room after the
    /// thinking, and no dialect is handed a budget its own `max_tokens` refuses
    /// (Anthropic 400s when the two meet).
    pub fn thinking_ceiling(&self) -> Option<u32> {
        self.output_tokens().map(|n| n / 2)
    }

    /// A provider that knows its own plan speaks through the override: a Codex
    /// subscription bills a flat rate, so there is no fast per-token price to
    /// read. Everyone else falls back to fast-tier pricing, so capability and
    /// billing can never disagree. The provider gate keeps that path to
    /// Anthropic-based providers, resolved through the base spec so oauth
    /// scripts keep it; Bedrock separately ignores `opts.fast` at request time.
    pub fn supports_fast(&self) -> bool {
        match self.supports_fast_override {
            Some(support) => support == FastSupport::Supported,
            None => {
                self.pricing.fast.is_some()
                    && plugin::native_spec(&self.provider)
                        .or_else(|| ProviderRegistry::for_slug(&self.provider))
                        .is_some_and(|m| m.slug == FAST_PROVIDER)
            }
        }
    }

    /// Whether definitions may carry [`crate::DEFER_LOADING_KEY`] and load
    /// through `tool_reference` blocks, so a mid-session load never rewrites
    /// the cached tools prefix.
    ///
    /// Needs both the endpoint and the model, see [`DeferralEndpoint`]. Every
    /// unknown errs towards no: a wrong no costs one cache rewrite per load,
    /// a wrong yes is a 400 or a definition the gateway silently drops.
    /// Anthropic's endpoint serves models without tool search (before the 4.5
    /// generation), so its table names the ones with it.
    pub fn supports_deferred_tools(&self) -> bool {
        let config = ProvidersConfig::load_or_default();
        let def = config.get(&self.provider);
        let configured_url = base_url_override(&self.provider).or_else(|| def?.base_url.clone());
        let model = ProviderRegistry::for_slug(&self.provider)
            .and_then(|spec| lookup_entry(spec.models(), &self.id)?.supports_deferred_tools);
        match deferral_endpoint(&self.provider, def, configured_url.as_deref()) {
            DeferralEndpoint::Unsupported => false,
            DeferralEndpoint::Builtin => model == Some(true),
            DeferralEndpoint::Declared => model != Some(false),
        }
    }

    /// Discovery has not answered yet, so the `false` from [`Self::supports_fast`]
    /// is provisional. Frontends park the user's wish instead of rejecting it.
    pub fn fast_pending(&self) -> bool {
        self.supports_fast_override == Some(FastSupport::Pending)
    }

    pub fn spec(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }

    /// How a subagent running `spec` is named beside this, its parent's model:
    /// nothing when it is the same model, the bare id under the same provider,
    /// the full spec otherwise.
    pub fn subagent_label<'a>(&self, spec: &'a str) -> Option<&'a str> {
        match spec.split_once('/') {
            Some((provider, id)) if provider == &*self.provider => (id != self.id).then_some(id),
            _ => Some(spec),
        }
    }

    /// A `provider.models` entry for this spec replaces the resolved window,
    /// then a `providers.toml` model row, then the entry for the provider, which
    /// only lowers, then the provider's ceiling or the global one. A session cap
    /// is applied later and only lowers further. A local endpoint ignores its
    /// model row, because the server's number is the window, but a
    /// `provider.models` entry is a statement you wrote and still applies.
    ///
    /// The entry for the provider is a guess about every model it names, so it
    /// only ever lowers. A window written for one large model must not hand a
    /// smaller one a limit it cannot serve, which would let compaction start too
    /// late and fail the request. Name the model instead to raise it.
    pub fn apply_configured_context(&mut self) {
        let current = self.context_window;
        let spec = self.spec();
        let stated = maki_config::model_entry(&spec)
            .and_then(|entry| entry.context_window)
            .or_else(|| stated_model_window(&self.provider, &self.id))
            .or_else(|| {
                maki_config::provider_entry(&self.provider)
                    .and_then(|entry| entry.context_window)
                    .filter(|window| *window < current)
            })
            .or_else(|| context_ceiling_for(&self.provider).filter(|ceiling| *ceiling < current));
        if let Some(window) = stated {
            self.context_window = window;
            self.sources.context_window = FactSource::Config;
        }
    }

    /// This model under a session's context window cap, `None` when the cap
    /// leaves the window as it is. A cap only ever lowers the window.
    pub fn capped_context(&self, cap: Option<u32>) -> Option<Model> {
        let cap = cap.filter(|&cap| cap < self.context_window)?;
        let mut model = self.clone();
        model.context_window = cap;
        model.sources.context_window = FactSource::Session;
        Some(model)
    }

    /// What the provider charges right now, so it is only ever correct for a
    /// turn that just finished: under a
    /// [`PricingSchedule`](crate::pricing::PricingSchedule) the answer moves
    /// with the clock. Anything historical wants [`Self::list_cost`].
    ///
    /// `None` on an unpriced model (oauth, local), so callers can hide the cost
    /// instead of showing a misleading "$0.000".
    ///
    /// A bill the provider sent us is the whole answer, so it skips both the
    /// table and the surcharge: it is already the price at this hour, and we
    /// have one even for a model nothing ever quoted a rate for. Except a bill
    /// of zero, which is all a free model ever sends, and free has always shown
    /// no cost rather than "$0.000".
    pub fn billed_cost(&self, usage: &TokenUsage, fast: bool) -> Option<f64> {
        if self.subsidised_by.is_some() {
            // Prepaid via a flat subscription: the turn ran, but nothing was
            // billed per-token. Still require a real price table so an
            // unpriced model does not report a false "$0.000".
            return self.list_cost(usage, fast).map(|_| 0.0);
        }
        usage.cost.filter(|bill| *bill > 0.0).or_else(|| {
            let cost = self.list_cost(usage, fast)?;
            let schedule =
                ProviderRegistry::for_slug(&self.provider).and_then(|m| m.pricing_schedule);
            Some(schedule.map_or(cost, |s| cost * s.multiplier_at(Timestamp::now())))
        })
    }

    /// The quoted rates, with no wall-clock surcharge. Deterministic, which is
    /// what makes it right for re-pricing a session whose turns never recorded
    /// what they paid: the rate back then is unknown, and the table price is
    /// the honest guess.
    ///
    /// `fast` arrives as the user's raw preference and is gated here, against
    /// *this* model. Callers often price a model they are not running (a
    /// session's per-model breakdown, a compaction model), so a gate on their
    /// side would answer for the wrong one.
    pub fn list_cost(&self, usage: &TokenUsage, fast: bool) -> Option<f64> {
        (!self.pricing.is_zero())
            .then(|| usage.estimate(&self.pricing, fast && self.supports_fast()))
    }

    /// What a subsidised turn *would* have cost at [`list_cost`]
    /// (Self::list_cost) rates, kept as a reference next to the `$0` it
    /// actually billed. `None` for every model that is not subsidised, so
    /// callers do not show a redundant list-price figure next to a real bill.
    pub fn subsidised_list_cost(&self, usage: &TokenUsage, fast: bool) -> Option<f64> {
        self.subsidised_by
            .is_some()
            .then(|| self.list_cost(usage, fast))
            .flatten()
    }

    /// Name of the subscription covering this model's cost (e.g. `"Max"`),
    /// or `None` when the model is billed per-token as usual.
    pub fn subsidy_source(&self) -> Option<&str> {
        self.subsidised_by.as_deref()
    }

    pub fn provider_display_name(&self) -> &'static str {
        ProviderRegistry::for_slug(&self.provider).map_or("Unknown", |m| m.display_name)
    }

    /// The model for a tier within given provider. This function only picks a
    /// model within the given provider. Use `resolve_tier()` when needed to
    /// resolve a model tier to model spec from any provider.
    pub fn from_tier(slug: &str, tier: ModelTier) -> Result<Self, ModelError> {
        if let Some(spec) = model_registry::spec_for_tier(slug, tier) {
            return Self::from_spec(&spec);
        }
        let entry = ProviderRegistry::find_default_for_tier(slug, tier)
            .ok_or_else(|| ModelError::NoDefault(slug.to_string(), tier))?;
        Self::from_spec(&format!("{slug}/{}", entry.prefixes[0]))
    }

    pub fn from_tier_with_policy(
        slug: &str,
        tier: ModelTier,
        policy: &ModelPolicy,
    ) -> Result<Self, ModelError> {
        if let Ok(model) = Self::from_tier_dynamic(slug, tier)
            && policy.allows(&model.spec())
        {
            return Ok(model);
        }

        let Some(spec) = ProviderRegistry::for_slug(slug) else {
            return Err(ModelError::NoAllowedModel(slug.to_string(), tier));
        };
        spec.models()
            .iter()
            .filter(|entry| entry.tier == tier)
            .flat_map(|entry| &entry.prefixes)
            .map(|model_id| format!("{slug}/{model_id}"))
            .find(|spec| policy.allows(spec))
            .map(|spec| Self::from_spec(&spec))
            .transpose()?
            .ok_or_else(|| ModelError::NoAllowedModel(slug.to_string(), tier))
    }

    pub fn from_tier_dynamic(slug: &str, tier: ModelTier) -> Result<Self, ModelError> {
        if ProviderRegistry::get(slug).is_some() {
            return Self::from_tier(slug, tier);
        }
        // One providers.toml read, three answers: a model declared at this tier,
        // the provider exists but declares nothing here (inherit the base
        // protocol default under the custom slug, keeping its tier and pricing),
        // or no such provider.
        match custom::resolve_tier(slug, tier) {
            custom::TierLookup::Model(model) => return Ok(model),
            custom::TierLookup::NoModelForTier(base) => {
                let entry = base
                    .models()
                    .iter()
                    .find(|e| e.default && e.tier == tier)
                    .ok_or_else(|| ModelError::NoDefault(slug.to_string(), tier))?;
                return Ok(Self::from_base(base, slug, &entry.prefixes[0]));
            }
            custom::TierLookup::Unknown => {}
        }
        Err(ModelError::UnsupportedProvider(slug.to_string()))
    }

    pub async fn from_spec_with_policy(
        spec: &str,
        policy: &ModelPolicy,
    ) -> Result<Self, ModelError> {
        if !policy.allows(spec) {
            return Err(ModelError::NotAllowed(spec.to_string()));
        }
        Self::from_spec_or_warm_catalog(spec).await
    }

    pub fn from_spec(spec: &str) -> Result<Self, ModelError> {
        let (slug, model_id) = spec.split_once('/').ok_or(ModelError::InvalidFormat)?;

        // The first two never fight over a slug. A plugin can't register a
        // built-in one, and `custom` steps aside for any slug a plugin
        // registered. models.dev goes last because it knows about everything,
        // and whatever this machine defines should win over it.
        if let Some(spec) = ProviderRegistry::get(slug) {
            return Ok(Self::from_base(spec, slug, model_id));
        }

        if let Some(model) = custom::lookup_model(slug, model_id) {
            return Ok(model);
        }

        if let Some(meta) = catalog::model_meta_if_available(slug, model_id) {
            return Ok(Self::from_catalog(slug, model_id, meta));
        }

        Err(ModelError::UnsupportedProvider(slug.to_string()))
    }

    /// An unknown slug may just mean the models.dev catalog has not been loaded
    /// yet, so retry once with a warm catalog. This waits for the fetch, which
    /// is why `from_spec` itself stays non-blocking: the UI draws with it.
    pub async fn from_spec_or_warm_catalog(spec: &str) -> Result<Self, ModelError> {
        match Self::from_spec(spec) {
            Err(ModelError::UnsupportedProvider(_)) => {
                catalog::warm_catalog().await;
                Self::from_spec(spec)
            }
            result => result,
        }
    }

    /// Free public models surfaced through the OpenCode provider (Zen/Go),
    /// using the catalog's definition of free (zero input and output price),
    /// the same one that gates `enable_free_models`, plus models a provider's
    /// `/models` call reported at an explicit zero price, plus a curated row
    /// that quotes zero for this exact id.
    ///
    /// Queries the live catalog rather than `self.pricing`, which may not yet
    /// reflect catalog prices when discovery hasn't seeded the registry, and
    /// which reads zero for "price unknown" too.
    pub fn is_free(&self) -> bool {
        self.discovered_free
            || catalog::free_model_if_available(&self.provider, &self.id)
            || self.curated_free()
    }

    /// A curated row that names this id was checked against the provider's own
    /// pricing page, so its zero is a real `$0` (zai's free glm rows) and not
    /// an empty table. A row reached by prefix prices a relative and says
    /// nothing about this id.
    fn curated_free(&self) -> bool {
        let Some(spec) = ProviderRegistry::for_slug(&self.provider) else {
            return false;
        };
        let sources = ModelSources::resolve(spec, &self.id);
        sources.exact
            && sources
                .entry
                .and_then(|entry| entry.pricing.as_ref())
                .is_some_and(ModelPricing::is_zero)
    }

    /// Free, metered, or unknown. Three states rather than [`Self::is_free`]'s
    /// two, because a zero [`Self::pricing`] covers both "$0" and "nobody ever
    /// quoted a rate": a caller that has to render the difference (the Lua
    /// model table) would otherwise publish "not free" for a model it knows
    /// nothing about.
    pub fn free(&self) -> Option<bool> {
        if self.is_free() {
            return Some(true);
        }
        (!self.pricing.is_zero()).then_some(false)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Non-cached input tokens. Total input = `input + cache_read + cache_creation`.
    /// u64 because a session accumulates these for its whole life; a u32
    /// running total saturates around 4.3 billion tokens.
    #[serde(rename = "input_tokens")]
    pub input: u64,
    #[serde(rename = "output_tokens")]
    pub output: u64,
    #[serde(rename = "cache_creation_input_tokens")]
    pub cache_creation: u64,
    #[serde(rename = "cache_read_input_tokens")]
    pub cache_read: u64,
    /// What this one response cost, straight from the provider, when it bothers
    /// to say (OpenRouter's `usage.cost`). Worth preferring on a router, where
    /// our table prices the model we asked for and the router bills for
    /// whichever upstream it picked.
    ///
    /// One response only, so it is neither summed nor stored. Sessions add up
    /// their bill a turn at a time in [`StoredTokenUsage::cost`].
    #[serde(skip)]
    pub cost: Option<f64>,
}

impl From<StoredTokenUsage> for TokenUsage {
    fn from(s: StoredTokenUsage) -> Self {
        Self {
            input: s.input,
            output: s.output,
            cache_creation: s.cache_creation,
            cache_read: s.cache_read,
            // A stored cost belongs to a whole session and this field to one
            // response, so there is nothing honest to carry across.
            cost: None,
        }
    }
}

impl TokenUsage {
    /// Ready to store, with what the turn was billed. No `From<TokenUsage>` on
    /// purpose: a caller that forgets the cost quietly loses money from the
    /// session total, so saying it out loud is mandatory.
    pub fn billed(&self, cost: Option<f64>) -> StoredTokenUsage {
        self.billed_with_subsidised_list_cost(cost, None)
    }

    /// Like [`billed`](Self::billed), but also records what a subsidised
    /// turn would have cost at the provider's list rates. `subsidised_list_cost`
    /// is `None` for every non-subsidised turn.
    pub fn billed_with_subsidised_list_cost(
        &self,
        cost: Option<f64>,
        subsidised_list_cost: Option<f64>,
    ) -> StoredTokenUsage {
        StoredTokenUsage {
            input: self.input,
            output: self.output,
            cache_creation: self.cache_creation,
            cache_read: self.cache_read,
            cost,
            subsidised_list_cost,
        }
    }

    pub fn total_input(&self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_creation)
    }

    pub fn context_tokens(&self) -> u64 {
        self.total_input().saturating_add(self.output)
    }

    pub fn format(&self, cost: Option<f64>) -> String {
        let tokens = format!(
            "{}↑ {}↓",
            format_tokens(self.total_input()),
            format_tokens(self.output)
        );
        match cost {
            Some(cost) => format!("{tokens} {}", format_cost(cost)),
            None => tokens,
        }
    }

    /// A running total shows only what it cost, or [`format`](Self::format)'s
    /// token counts when nothing priced it.
    pub fn format_total_cost(&self, cost: Option<f64>) -> String {
        match cost {
            Some(cost) => format_cost(cost),
            None => self.format(None),
        }
    }

    /// Crate-private on purpose: pricing outside [`Model`] skips the provider's
    /// schedule, and the bill it may have sent us.
    pub(crate) fn estimate(&self, pricing: &ModelPricing, fast: bool) -> f64 {
        let (input, output, cache_write, cache_read) = pricing.rates(fast);
        self.input as f64 * input / PER_MILLION
            + self.output as f64 * output / PER_MILLION
            + self.cache_creation as f64 * cache_write / PER_MILLION
            + self.cache_read as f64 * cache_read / PER_MILLION
    }
}

pub fn format_tokens(tokens: impl Into<u64>) -> String {
    let tokens = tokens.into();
    match tokens {
        0..1_000 => tokens.to_string(),
        1_000..1_000_000 => format!("{:.1}k", tokens as f64 / 1_000.0),
        _ => format!("{:.1}m", tokens as f64 / 1_000_000.0),
    }
}

pub fn format_elapsed(secs: u64) -> String {
    if secs < SECS_PER_MINUTE {
        format!("{secs}s")
    } else if secs < SECS_PER_HOUR {
        format!("{}m{:02}s", secs / SECS_PER_MINUTE, secs % SECS_PER_MINUTE)
    } else {
        format!(
            "{}h{:02}m",
            secs / SECS_PER_HOUR,
            secs % SECS_PER_HOUR / SECS_PER_MINUTE
        )
    }
}

fn format_cost(cost: f64) -> String {
    format!("${cost:.3}")
}

impl AddAssign for TokenUsage {
    fn add_assign(&mut self, rhs: Self) {
        self.input = self.input.saturating_add(rhs.input);
        self.output = self.output.saturating_add(rhs.output);
        self.cache_creation = self.cache_creation.saturating_add(rhs.cache_creation);
        self.cache_read = self.cache_read.saturating_add(rhs.cache_read);
        // Only some responses arrive with a bill, so a running total of them is
        // part paid and part missing while looking like the lot.
        self.cost = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{isolated_home, register_bundled};
    use maki_config::providers::{ModelDef, ProviderDef, ProvidersConfig};
    use serde_json::json;
    use std::collections::BTreeMap;
    use test_case::test_case;

    const NATIVE_LADDER: [&str; 5] = ["off", "adaptive", "low", "medium", "xhigh"];
    const TOGGLE_LADDER: [&str; 2] = ["off", "adaptive"];
    const PARENT_PROVIDER: &str = "anthropic";
    const PARENT_ID: &str = "claude-opus-4-8";

    fn policy(allowed: &[&str], excluded: &[&str]) -> ModelPolicy {
        ModelPolicy::new(
            &allowed
                .iter()
                .map(|pattern| (*pattern).into())
                .collect::<Vec<_>>(),
            &excluded
                .iter()
                .map(|pattern| (*pattern).into())
                .collect::<Vec<_>>(),
        )
        .unwrap()
    }

    const TIERS: [ModelTier; 4] = [
        ModelTier::Weak,
        ModelTier::Medium,
        ModelTier::Strong,
        ModelTier::Compaction,
    ];

    const EPSILON: f64 = 1e-10;

    /// A declared provider with a surcharge like DeepSeek's peak hours, and one
    /// priced text-only model. The window covers the whole day, so the bill
    /// does not depend on when the test runs.
    const SCHEDULED_SLUG: &str = "scheduled-plugin";
    const SCHEDULED_MODEL: &str = "priced-model";
    const SCHEDULED_SPEC: &str = "scheduled-plugin/priced-model";
    const UNPRICED_SCHEDULED_SPEC: &str = "scheduled-plugin/my-custom-model";
    const SCHEDULED_HOST: &str = "scheduled.example";
    const SURCHARGE: f64 = 2.0;
    const MILLION: u64 = 1_000_000;
    const INPUT_ONLY: TokenUsage = TokenUsage {
        input: MILLION,
        output: 0,
        cache_creation: 0,
        cache_read: 0,
        cost: None,
    };
    /// Four counters that cannot be confused with each other.
    const COUNTERS: TokenUsage = TokenUsage {
        input: 11,
        output: 22,
        cache_creation: 33,
        cache_read: 44,
        cost: None,
    };
    const RECORDED_COST: f64 = 0.25;
    const FREE_MEANS_A_KNOWN_ZERO: &str = "only a price discovery reported as zero means free";
    const TABLE_MUST_NOT_AGREE_BY_LUCK: &str =
        "the table has to disagree, or preferring the bill proves nothing";
    const PAID_PRICING: ModelPricing = ModelPricing::per_million(3.0, 15.0, 0.0, 0.0);

    /// Two rows where one prefix extends the other, so row order cannot be
    /// what decides the match.
    const PREFIX_TABLE: [&[&str]; 3] = [&["glm-5"], &["glm-5-code"], &["claude-sonnet-4-5"]];

    #[test_case(&["claude-sonnet-4-5"], "claude-sonnet-4-5"; "the id itself")]
    #[test_case(&["claude-sonnet-4-5"], "claude-sonnet-4-5-20250929"; "anthropic snapshot")]
    #[test_case(&["gpt-5.4"], "gpt-5.4-2026-03-11"; "openai snapshot")]
    fn a_curated_row_names_its_own_dated_snapshots(prefixes: &[&str], model_id: &str) {
        assert!(names_exactly(&entry_named(prefixes), model_id));
    }

    /// Each of these is a different model that merely starts with the row's id.
    /// Letting the row answer for them is how `glm-5.4` would bill at `glm-5`
    /// rates forever, silently, rather than reading models.dev.
    #[test_case(&["glm-5"], "glm-5.4"; "version bump")]
    #[test_case(&["glm-5"], "glm-5-code"; "named variant")]
    #[test_case(&["claude-opus-5"], "claude-opus-5-2"; "version bump behind a dash")]
    #[test_case(&["deepseek-flash"], "deepseek-flash-preview"; "preview of a relative")]
    fn a_curated_row_does_not_name_its_relatives(prefixes: &[&str], model_id: &str) {
        let entry = entry_named(prefixes);
        assert!(!names_exactly(&entry, model_id));
        assert!(
            lookup_entry(std::slice::from_ref(&entry), model_id).is_some(),
            "still the right row for family and tier, just not for rates"
        );
    }

    fn entry_named(prefixes: &[&str]) -> ModelEntry {
        ModelEntry {
            prefixes: prefixes.iter().map(ToString::to_string).collect(),
            ..ModelEntry::default()
        }
    }

    fn curated_table() -> Vec<ModelEntry> {
        PREFIX_TABLE.iter().map(|p| entry_named(p)).collect()
    }

    #[test_case("glm-5-code-plus", Some(1) ; "the_longer_of_two_matches")]
    #[test_case("glm-5.4", Some(0) ; "only_the_shorter_matches")]
    #[test_case("claude-sonnet-4-5-20250929", Some(2) ; "dated_snapshot")]
    #[test_case("gpt-5.6", None ; "no_row_matches")]
    fn longest_prefix_wins(model_id: &str, expected: Option<usize>) {
        let entries = curated_table();

        let matched = lookup_entry(&entries, model_id);

        assert_eq!(
            matched.map(|entry| entry.prefixes.as_slice()),
            expected.map(|row| entries[row].prefixes.as_slice())
        );
    }

    const DECLARED_ID: &str = "acme-large";
    const UNKNOWN_FIELD: &str = "unknown field";

    fn declared(row: Value) -> Result<ModelEntry, serde_json::Error> {
        serde_json::from_value(row)
    }

    /// The plugin surface keeps the defaults it documents, which the curated
    /// file sharing the row must not tighten. Limits stay unset here, for the
    /// provider to fill in.
    #[test]
    fn a_declared_row_defaults_what_it_leaves_out() {
        let row = declared(json!({ "prefixes": [DECLARED_ID] })).unwrap();

        assert_eq!(row.tier, ModelTier::Medium);
        assert!(row.max_output_tokens.is_none());
        assert!(row.context_window.is_none());
        assert!(row.pricing.is_none());
        assert!(row.supports_vision.is_none());
        assert!(!row.requires_thinking);
    }

    /// Plugins spell it `supports_vision`. The curated file's `vision` would be
    /// silently ignored if it slipped through.
    #[test]
    fn a_declared_row_refuses_the_curated_vision_key() {
        let error = declared(json!({ "prefixes": [DECLARED_ID], "vision": true })).unwrap_err();

        assert!(error.to_string().contains(UNKNOWN_FIELD), "{error}");
    }

    #[test_case(999, "999"         ; "under_thousand")]
    #[test_case(1_000, "1.0k"      ; "thousand")]
    #[test_case(999_999, "1000.0k" ; "just_under_million")]
    #[test_case(1_000_000, "1.0m"  ; "million")]
    fn format_tokens_display(tokens: u64, expected: &str) {
        assert_eq!(format_tokens(tokens), expected);
    }

    #[test_case(5,    "5s"     ; "seconds")]
    #[test_case(72,   "1m12s"  ; "minutes")]
    #[test_case(3725, "1h02m"  ; "hours")]
    fn format_elapsed_display(secs: u64, expected: &str) {
        assert_eq!(format_elapsed(secs), expected);
    }

    #[test_case(TokenUsage { input: 12_000, output: 456, cache_creation: 200, cache_read: 100, cost: None }, None, "12.3k↑ 456↓" ; "without_cost")]
    #[test_case(TokenUsage { input: 1_000_000, output: 100_000, cache_creation: 200_000, cache_read: 500_000, cost: None }, Some(5.4), "1.7m↑ 100.0k↓ $5.400" ; "with_cost")]
    #[test_case(TokenUsage { input: u64::from(u32::MAX) + 1, output: 1, cache_creation: 1, cache_read: 1, cost: None }, None, "4295.0m↑ 1↓" ; "past_u32_max")]
    fn usage_formatting(usage: TokenUsage, cost: Option<f64>, expected: &str) {
        assert_eq!(usage.format(cost), expected);
    }

    #[test_case(Some(1.5), "$1.500"      ; "priced_shows_only_the_cost")]
    #[test_case(None,      "12.3k↑ 456↓" ; "unpriced_falls_back_to_tokens")]
    fn total_cost_formatting(cost: Option<f64>, expected: &str) {
        let usage = TokenUsage {
            input: 12_000,
            output: 456,
            cache_creation: 200,
            cache_read: 100,
            ..Default::default()
        };
        assert_eq!(usage.format_total_cost(cost), expected);
    }

    #[test_case("no-slash-here", ModelError::InvalidFormat ; "invalid_format")]
    #[test_case("foobar/gpt-4", ModelError::UnsupportedProvider("foobar".into()) ; "unsupported_provider")]
    fn from_spec_errors(spec: &str, expected: ModelError) {
        let err = Model::from_spec(spec).unwrap_err();
        assert_eq!(
            std::mem::discriminant(&err),
            std::mem::discriminant(&expected)
        );
    }

    #[tokio::test]
    async fn from_spec_with_policy_rejects_disallowed_exact_spec() {
        let policy = policy(&["anthropic/*"], &[]);
        let spec = "openai/gpt-5.6-sol";

        let error = Model::from_spec_with_policy(spec, &policy)
            .await
            .unwrap_err();

        assert!(matches!(error, ModelError::NotAllowed(disallowed) if disallowed == spec));
    }

    const SMALL_CAP: u32 = 8_192;
    const TURN_BUDGET: u32 = 32_768;

    /// Providers that resolve limits per request rewrite `max_output_tokens`
    /// after the agent sized the turn, so a budget above the cap they report
    /// must not survive to the wire.
    #[test_case(Some(TURN_BUDGET), Some(SMALL_CAP), Some(SMALL_CAP) ; "a_lowered_cap_clamps_the_budget")]
    #[test_case(Some(SMALL_CAP), Some(TURN_BUDGET), Some(SMALL_CAP) ; "a_trimmed_turn_is_what_the_request_carries")]
    #[test_case(None, Some(SMALL_CAP), Some(SMALL_CAP) ; "an_untrimmed_turn_leaves_the_cap_standing")]
    #[test_case(Some(TURN_BUDGET), None, Some(TURN_BUDGET) ; "an_undeclared_cap_keeps_the_budget")]
    #[test_case(None, None, None ; "nothing_to_send")]
    fn output_tokens_never_exceeds_the_declared_cap(
        turn_output_tokens: Option<u32>,
        max_output_tokens: Option<u32>,
        expected: Option<u32>,
    ) {
        let model = Model {
            turn_output_tokens,
            max_output_tokens,
            ..Model::from_spec("openai/gpt-5.6-sol").unwrap()
        };

        assert_eq!(model.output_tokens(), expected);
    }

    const CATALOG_WINDOW: u32 = 200_000;

    #[test_case(Some(50_000), Some(50_000) ; "a_lower_cap_bites")]
    #[test_case(Some(CATALOG_WINDOW), None ; "a_cap_at_the_window_leaves_it")]
    #[test_case(Some(1_000_000), None ; "a_cap_never_raises_the_window")]
    #[test_case(None, None ; "no_cap")]
    fn capped_context_only_lowers_the_window(cap: Option<u32>, expected: Option<u32>) {
        let model = Model {
            context_window: CATALOG_WINDOW,
            ..Model::from_spec("openai/gpt-5.6-sol").unwrap()
        };

        let capped = model.capped_context(cap);

        assert_eq!(capped.as_ref().map(|m| m.context_window), expected);
        if let Some(capped) = capped {
            assert_eq!(capped.sources.context_window, FactSource::Session);
        }
    }

    #[tokio::test]
    async fn from_spec_with_policy_resolves_allowed_exact_spec() {
        let policy = policy(&["openai/gpt-5.6-sol"], &[]);

        let model = Model::from_spec_with_policy("openai/gpt-5.6-sol", &policy)
            .await
            .unwrap();

        assert_eq!(model.spec(), "openai/gpt-5.6-sol");
    }

    #[test]
    fn tier_with_policy_uses_allowed_alternative() {
        let policy = policy(&["openai/gpt-5.4-nano"], &[]);

        let model = Model::from_tier_with_policy("openai", ModelTier::Weak, &policy).unwrap();

        assert_eq!(model.spec(), "openai/gpt-5.4-nano");
        assert_eq!(model.tier, ModelTier::Weak);
    }

    #[test]
    fn tier_with_policy_errors_without_allowed_candidate() {
        let policy = policy(&["anthropic/*"], &[]);

        let error = Model::from_tier_with_policy("openai", ModelTier::Weak, &policy).unwrap_err();

        assert!(matches!(
            error,
            ModelError::NoAllowedModel(provider, ModelTier::Weak) if provider == "openai"
        ));
    }

    #[test]
    fn total_input_includes_cached_tokens() {
        let usage = TokenUsage {
            input: 5_000,
            output: 1_000,
            cache_creation: 10_000,
            cache_read: 150_000,
            ..Default::default()
        };
        assert_eq!(usage.total_input(), 165_000);
    }

    #[test]
    fn estimate_computes_all_token_types() {
        let pricing = ModelPricing::per_million(3.00, 15.00, 3.75, 0.30);
        let usage = TokenUsage {
            input: 1_000_000,
            output: 100_000,
            cache_creation: 200_000,
            cache_read: 500_000,
            ..Default::default()
        };
        let cost = usage.estimate(&pricing, false);
        let expected = 3.0 + 1.5 + 0.75 + 0.15;
        assert!((cost - expected).abs() < 1e-10);
    }

    /// A bill wins outright, and the two ways it used to get lost are the two
    /// cases here: DeepSeek would have scaled it by the hour on top, and an
    /// unpriced model would have thrown it away for having no rate to quote.
    #[test_case(SCHEDULED_SPEC ; "priced_and_scheduled")]
    #[test_case(UNPRICED_SCHEDULED_SPEC ; "unpriced")]
    fn a_reported_cost_is_the_whole_answer(spec: &str) {
        register_scheduled();
        let model = Model::from_spec(spec).unwrap();
        let billed = TokenUsage {
            cost: Some(RECORDED_COST),
            ..INPUT_ONLY
        };
        assert_ne!(
            model.billed_cost(&INPUT_ONLY, false),
            Some(RECORDED_COST),
            "{TABLE_MUST_NOT_AGREE_BY_LUCK}"
        );
        assert_eq!(model.billed_cost(&billed, false), Some(RECORDED_COST));
    }

    /// Only some responses arrive with a bill, so a total of them would be part
    /// paid and part missing while looking like the whole session.
    #[test]
    fn adding_usage_sums_counters_and_drops_the_bill() {
        let mut total = TokenUsage {
            cost: Some(RECORDED_COST),
            ..COUNTERS
        };
        total += TokenUsage {
            cost: Some(RECORDED_COST),
            ..COUNTERS
        };
        assert_eq!(total.input, COUNTERS.input * 2);
        assert_eq!(total.cost, None);
    }

    #[test]
    fn running_total_past_u32_max_keeps_counting() {
        let mut total = TokenUsage {
            input: u32::MAX as u64,
            ..Default::default()
        };
        total += TokenUsage {
            input: 1_000,
            ..Default::default()
        };
        assert_eq!(total.input, u32::MAX as u64 + 1_000);
        assert_eq!(format_tokens(total.input), "4295.0m");
    }

    #[test]
    fn fast_mode_applies_premium_rates() {
        let pricing = ModelPricing {
            fast: Some(FastPricing {
                input: 30.00,
                output: 150.00,
            }),
            ..ModelPricing::per_million(5.00, 25.00, 6.25, 0.50)
        };
        let usage = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            cache_creation: 1_000_000,
            cache_read: 1_000_000,
            ..Default::default()
        };
        let fast = usage.estimate(&pricing, true);
        let expected = 30.0 + 150.0 + 37.5 + 3.0;
        assert!((fast - expected).abs() < 1e-10);
        assert!(fast > usage.estimate(&pricing, false));
    }

    #[test]
    fn fast_flag_ignored_without_fast_tier() {
        let pricing = ModelPricing::per_million(3.00, 15.00, 3.75, 0.30);
        let usage = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            cache_creation: 0,
            cache_read: 0,
            ..Default::default()
        };
        assert_eq!(
            usage.estimate(&pricing, true),
            usage.estimate(&pricing, false)
        );
    }

    #[test]
    fn fast_pricing_is_always_a_premium() {
        for spec in ProviderRegistry::all_compiled() {
            for entry in spec.models() {
                let Some(pricing) = &entry.pricing else {
                    continue;
                };
                let Some(fast) = &pricing.fast else {
                    continue;
                };
                assert!(
                    fast.input >= pricing.input && fast.output >= pricing.output,
                    "{}/{}: fast pricing must not be cheaper than standard",
                    spec.slug,
                    entry.prefixes[0],
                );
            }
        }
    }

    #[test_case("anthropic/claude-opus-4-8", None ; "same_model_is_hidden")]
    #[test_case("anthropic/claude-haiku-4-5", Some("claude-haiku-4-5") ; "same_provider_names_only_the_id")]
    #[test_case("openai/gpt-5.4-nano", Some("openai/gpt-5.4-nano") ; "other_provider_keeps_the_spec")]
    #[test_case("anthropic-oauth/claude-opus-4-8", Some("anthropic-oauth/claude-opus-4-8") ; "same_id_under_other_provider_keeps_the_spec")]
    fn subagent_label_names_only_what_differs(spec: &str, expected: Option<&str>) {
        let parent = Model::from_base(
            ProviderRegistry::get(PARENT_PROVIDER).unwrap(),
            PARENT_PROVIDER,
            PARENT_ID,
        );
        assert_eq!(parent.subagent_label(spec), expected);
    }

    #[test_case("opencode/nvidia/openai/gpt-oss-120b", "nvidia/openai/gpt-oss-120b" ; "four_levels")]
    #[test_case("opencode/opencode/big-pickle", "opencode/big-pickle"               ; "three_levels")]
    fn opencode_from_spec_keeps_the_nested_id(spec: &str, id: &str) {
        let model = Model::from_spec(spec).unwrap();
        assert_eq!(model.provider, Arc::<str>::from("opencode"));
        assert_eq!(model.id, id);
        assert_eq!(model.spec(), spec);
    }

    #[test]
    fn from_tier_covers_all_providers_and_round_trips() {
        for spec in ProviderRegistry::all_compiled() {
            if spec.accepts_arbitrary_models {
                continue;
            }
            let slug: Arc<str> = Arc::from(spec.slug);
            for &tier in &TIERS {
                // Compaction is user-assigned only, not in static registry
                if tier == ModelTier::Compaction {
                    continue;
                }
                let model = Model::from_tier(spec.slug, tier).unwrap();
                assert_eq!(model.provider, slug);
                assert_eq!(model.tier, tier);
                let max_output = model.max_output_tokens.unwrap();
                assert!(max_output > 0);
                assert!(model.context_window >= max_output);
                let round = Model::from_spec(&model.spec()).unwrap();
                assert_eq!(round.id, model.id);
                assert_eq!(round.provider, model.provider);
            }
        }
    }

    #[test]
    fn exactly_one_default_per_provider_tier() {
        for spec in ProviderRegistry::all_compiled() {
            if spec.accepts_arbitrary_models {
                continue;
            }
            let entries = spec.models();
            for &tier in &TIERS {
                // Compaction is user-assigned only, not in static registry
                if tier == ModelTier::Compaction {
                    continue;
                }
                let count = entries
                    .iter()
                    .filter(|e| e.tier == tier && e.default)
                    .count();
                assert_eq!(
                    count, 1,
                    "{}/{}: expected exactly 1 default, found {count}",
                    spec.slug, tier
                );
            }
        }
    }

    #[test_case("anthropic/claude-99-turbo", "anthropic", "claude-99-turbo" ; "unknown_anthropic_model_accepted")]
    #[test_case("zai/glm-99", "zai", "glm-99" ; "unknown_zai_model_accepted")]
    #[test_case("openai/gpt-99", "openai", "gpt-99" ; "unknown_openai_model_accepted")]
    #[test_case("xai/grok-99", "xai", "grok-99" ; "unknown_xai_model_accepted")]
    #[test_case("ollama/my-custom-model", "ollama", "my-custom-model" ; "unknown_ollama_model_accepted")]
    #[test_case(UNPRICED_SCHEDULED_SPEC, SCHEDULED_SLUG, "my-custom-model" ; "unknown_declared_model_accepted")]
    fn unknown_model_accepted(spec: &str, expected_slug: &str, expected_id: &str) {
        register_scheduled();
        let model = Model::from_spec(spec).unwrap();
        assert_eq!(model.provider, Arc::<str>::from(expected_slug));
        assert_eq!(model.id, expected_id);
        let spec = ProviderRegistry::get(expected_slug).unwrap();
        assert_eq!(model.family, spec.family);
    }

    #[test]
    fn from_base_unknown_model_uses_provider_fallbacks() {
        // Deliberately fake id so this stays valid when the model table changes.
        let model = Model::from_base(
            ProviderRegistry::get("anthropic").unwrap(),
            "anthropic",
            "claude-nonexistent-99",
        );
        assert_eq!(model.provider, Arc::<str>::from("anthropic"));
        assert_eq!(model.id, "claude-nonexistent-99");
        assert_eq!(model.spec(), "anthropic/claude-nonexistent-99");
        assert_eq!(model.family, ModelFamily::Claude);
        assert_eq!(model.max_output_tokens, Some(128_000));
        assert_eq!(model.context_window, 200_000);
        let p = &model.pricing;
        assert_eq!(
            (p.input, p.output, p.cache_write, p.cache_read),
            (0.0, 0.0, 0.0, 0.0)
        );
    }

    #[test_case("anthropic/claude-opus-4-8",       true  ; "claude")]
    #[test_case("openai/gpt-5.4",                   true  ; "gpt")]
    #[test_case("xai/grok-4.6",                     true  ; "grok")]
    #[test_case("google/gemini-2.5-pro",            true  ; "gemini")]
    #[test_case("copilot/claude-opus-4.7",          true  ; "copilot_entry_beats_generic_family")]
    #[test_case("zai/glm-5-code",                   false ; "glm_code_text_only")]
    #[test_case(SCHEDULED_SPEC,                     false ; "declared_text_only")]
    #[test_case("anthropic/claude-nonexistent-99",  true  ; "unknown_model_uses_family_fallback")]
    #[test_case(UNPRICED_SCHEDULED_SPEC,            false ; "unknown_generic_defaults_off")]
    fn vision_resolved_from_entry_or_family(spec: &str, expected: bool) {
        register_scheduled();
        assert_eq!(Model::from_spec(spec).unwrap().supports_vision(), expected);
    }

    #[test_case("anthropic", None, None, DeferralEndpoint::Builtin ; "anthropic_row_declares_it")]
    #[test_case("anthropic", None, Some("https://api.anthropic.com/v1/messages"), DeferralEndpoint::Builtin ; "own_host_spelled_out")]
    #[test_case("anthropic", None, Some("https://gateway.example.com"), DeferralEndpoint::Unsupported ; "rerouted_builtin_must_opt_in")]
    #[test_case("anthropic", Some(true), Some("https://gateway.example.com"), DeferralEndpoint::Declared ; "rerouted_builtin_opted_in")]
    #[test_case("openai", None, None, DeferralEndpoint::Unsupported ; "other_builtin")]
    #[test_case("copilot", None, None, DeferralEndpoint::Unsupported ; "claude_behind_another_protocol")]
    #[test_case("claude-gateway", None, None, DeferralEndpoint::Unsupported ; "custom_slug_must_opt_in")]
    #[test_case("claude-gateway", Some(true), None, DeferralEndpoint::Declared ; "custom_slug_opted_in")]
    #[test_case("anthropic", Some(false), None, DeferralEndpoint::Unsupported ; "providers_toml_outranks_the_builtin_row")]
    fn deferral_endpoint_is_vouched_for(
        slug: &str,
        declared: Option<bool>,
        configured_url: Option<&str>,
        expected: DeferralEndpoint,
    ) {
        let def = ProviderDef {
            supports_deferred_tools: declared,
            ..ProviderDef::default()
        };
        assert_eq!(
            deferral_endpoint(slug, Some(&def), configured_url),
            expected
        );
    }

    #[test_case("anthropic/claude-opus-5", true ; "current_model")]
    #[test_case("anthropic/claude-haiku-4-5-20251001", true ; "haiku_4_5_snapshot")]
    #[test_case("anthropic/claude-sonnet-4-5", true ; "longer_prefix_outranks_the_vetoed_row")]
    #[test_case("anthropic/claude-sonnet-4-20250514", false ; "sonnet_4")]
    #[test_case("anthropic/claude-opus-4-1", false ; "opus_4_1")]
    #[test_case("anthropic/claude-opus-4-20250514", false ; "opus_4_0_snapshot")]
    #[test_case("anthropic/claude-3-5-haiku-20241022", false ; "model_missing_from_the_table")]
    #[test_case("openai/gpt-5", false ; "endpoint_without_support")]
    fn deferred_tools_need_the_endpoint_and_the_model(spec: &str, expected: bool) {
        let _home = isolated_home();
        assert_eq!(
            Model::from_spec(spec).unwrap().supports_deferred_tools(),
            expected
        );
    }

    #[test_case("claude-opus-5",    true  ; "entry_with_fast_pricing")]
    #[test_case("claude-opus-5-1m", true  ; "long_context_suffix_still_matches_prefix")]
    #[test_case("claude-opus-4-7",  false ; "fast_withdrawn_from_the_table")]
    #[test_case("claude-sonnet-5",  false ; "entry_without_fast_pricing")]
    #[test_case("claude-opus-99",   false ; "no_entry_at_all")]
    fn supports_fast_follows_anthropic_table(model_id: &str, expected: bool) {
        let model = Model::from_base(
            ProviderRegistry::get("anthropic").unwrap(),
            "anthropic",
            model_id,
        );
        assert_eq!(model.supports_fast(), expected);
    }

    #[test_case("google/gemini-2.5-pro", Some(FastSupport::Supported), true ; "override_enables_without_fast_pricing")]
    #[test_case("anthropic/claude-opus-5", Some(FastSupport::Unsupported), false ; "override_disables_native_support")]
    #[test_case("anthropic/claude-opus-5", None, true ; "no_override_falls_back_to_pricing")]
    #[test_case("anthropic/claude-opus-5", Some(FastSupport::Pending), false ; "pending_disables_native_support")]
    fn supports_fast_respects_override(
        spec: &str,
        fast_override: Option<FastSupport>,
        expected: bool,
    ) {
        let mut model = Model::from_spec(spec).unwrap();
        model.supports_fast_override = fast_override;
        assert_eq!(model.supports_fast(), expected);
    }

    #[test_case("google/gemini-2.5-pro" ; "non_anthropic")]
    #[test_case("anthropic/claude-sonnet-5" ; "anthropic")]
    fn fast_override_without_fast_pricing_uses_standard_rates(spec: &str) {
        let mut model = Model::from_spec(spec).unwrap();
        model.supports_fast_override = Some(FastSupport::Supported);
        assert!(model.supports_fast());
        assert!(model.pricing.fast.is_none());
        assert!(!model.pricing.is_zero());
        assert_eq!(
            model.list_cost(&COUNTERS, true),
            Some(COUNTERS.estimate(&model.pricing, false))
        );
    }

    /// Without an override, fast mode is Anthropic-only, so a fast rate that
    /// lands on anyone else is dead weight: nobody can turn it on, and an
    /// `always_fast` carried in from config must not quietly reprice the
    /// session with it.
    #[test]
    fn fast_pricing_on_a_non_anthropic_model_stays_inert() {
        let mut model = Model::from_base(
            ProviderRegistry::get("google").unwrap(),
            "google",
            "gemini-2.5-pro",
        );
        model.pricing.fast = Some(FastPricing {
            input: 30.0,
            output: 150.0,
        });
        assert!(!model.supports_fast());

        let standard = model
            .list_cost(&INPUT_ONLY, false)
            .expect("the table prices this model");
        assert_eq!(model.list_cost(&INPUT_ONLY, true), Some(standard));
    }

    #[test]
    fn discovered_vision_flows_into_curated_provider_model() {
        model_registry::set_known_models(
            "xai",
            vec![
                ModelInfo {
                    supports_vision: Some(true),
                    ..ModelInfo::id_only("test-vision".into())
                },
                ModelInfo::id_only("test-blind".into()),
            ],
        );

        let vision = |id| Model::from_spec(id).unwrap().supports_vision();
        assert!(vision("xai/test-vision"));
        assert!(!vision("xai/test-blind"));
    }

    #[test]
    fn discovered_thinking_flows_into_ollama_model() {
        model_registry::set_known_models(
            "ollama",
            vec![
                ModelInfo {
                    supports_thinking: Some(true),
                    ..ModelInfo::id_only("test-thinker".into())
                },
                ModelInfo::id_only("test-thinkless".into()),
            ],
        );

        let thinking = |id| Model::from_spec(id).unwrap().supports_thinking();
        assert!(thinking("ollama/test-thinker"));
        assert!(!thinking("ollama/test-thinkless"));
    }

    #[test]
    fn discovered_context_window_flows_into_from_base_for_unknown_model() {
        let model_id = "test-discovered-context-window-model";
        let expected_window: u32 = 131_072;

        model_registry::set_known_models(
            "ollama",
            vec![ModelInfo {
                context_window: Some(expected_window),
                ..ModelInfo::id_only(model_id.to_string())
            }],
        );

        let model = Model::from_base(ProviderRegistry::get("ollama").unwrap(), "ollama", model_id);
        assert_eq!(model.context_window, expected_window);

        // A dynamic/custom slug shares its base provider's discovery.
        let wrapped = Model::from_base(
            ProviderRegistry::get("ollama").unwrap(),
            "my-ollama-wrap",
            model_id,
        );
        assert_eq!(wrapped.spec(), format!("my-ollama-wrap/{model_id}"));
        assert_eq!(wrapped.context_window, expected_window);
    }

    const ROW_WINS: &str = "a providers.toml row replaces the resolved window";
    const CEILING_CAPS: &str = "a ceiling only lowers a model with no row";
    const ROW_BEATS_CEILING: &str = "a model row replaces the ceiling";
    const PROVIDER_REPLACES_GLOBAL: &str = "a provider ceiling replaces the global one";
    const LOCAL_IGNORES_ROW: &str = "a local endpoint ignores its model row";
    const CONTEXT_SPEC: &str = "anthropic/claude-sonnet-4-20250514";
    const CONTEXT_ID: &str = "claude-sonnet-4-20250514";
    const ENTRY_BEATS_ROW: &str = "a provider.models entry for the spec beats a row";
    const ROW_BEATS_PROVIDER_ENTRY: &str = "a row names one model, so it beats the provider entry";
    const PROVIDER_ENTRY_BEATS_CEILING: &str = "a provider entry beats the ceiling";
    const PROVIDER_ENTRY_ONLY_LOWERS: &str = "the entry for the provider only lowers the window";

    fn model_window(window: Option<u32>) -> maki_config::ModelDefaults {
        maki_config::ModelDefaults {
            thinking: None,
            context_window: window,
        }
    }

    fn install_model_window(key: &str, window: Option<u32>) {
        maki_config::install_model_settings(
            None,
            BTreeMap::from([(key.to_string(), model_window(window))]),
        );
    }

    /// Every model resolution reads the installed settings, so a test that
    /// installs one has to put the empty table back. Leaving it behind makes
    /// the tests below depend on the order the runner picks them in.
    struct RestoreEmptyModels;

    impl Drop for RestoreEmptyModels {
        fn drop(&mut self) {
            maki_config::install_model_settings(None, BTreeMap::new());
        }
    }

    fn write_limits(slug: &str, ceiling: Option<u32>, row: Option<(&str, u32)>) {
        let models = row.into_iter().map(|(id, window)| ModelDef {
            id: id.into(),
            context_window: Some(window),
            ..ModelDef::default()
        });
        let def = ProviderDef {
            context_window: ceiling,
            models: models.collect(),
            ..ProviderDef::default()
        };
        let mut config = ProvidersConfig::load_or_default();
        config.upsert(slug.to_string(), def);
        config.save().expect("save providers.toml");
    }

    #[test]
    fn a_model_row_replaces_the_window_in_either_direction() {
        let _home = isolated_home();
        let before = Model::from_spec(CONTEXT_SPEC).unwrap().context_window;
        let raised = before.saturating_add(1);
        write_limits("anthropic", None, Some((CONTEXT_ID, raised)));
        let model = Model::from_spec(CONTEXT_SPEC).unwrap();
        assert_eq!(model.context_window, raised, "{ROW_WINS}");
        assert_eq!(
            model.sources.context_window,
            FactSource::Config,
            "{ROW_WINS}"
        );

        let lowered = before / 2;
        write_limits("anthropic", None, Some((CONTEXT_ID, lowered)));
        let model = Model::from_spec(CONTEXT_SPEC).unwrap();
        assert_eq!(model.context_window, lowered, "{ROW_WINS}");
    }

    #[test]
    fn a_provider_ceiling_caps_until_a_row_replaces_it() {
        let _home = isolated_home();
        let before = Model::from_spec(CONTEXT_SPEC).unwrap().context_window;
        let ceiling = before / 2;
        write_limits("anthropic", Some(ceiling), None);
        let capped = Model::from_spec(CONTEXT_SPEC).unwrap();
        assert_eq!(capped.context_window, ceiling, "{CEILING_CAPS}");
        assert_eq!(
            capped.sources.context_window,
            FactSource::Config,
            "{CEILING_CAPS}"
        );

        write_limits("anthropic", Some(ceiling), Some((CONTEXT_ID, before)));
        let row = Model::from_spec(CONTEXT_SPEC).unwrap();
        assert_eq!(row.context_window, before, "{ROW_BEATS_CEILING}");
    }

    #[test]
    fn a_model_entry_beats_a_providers_toml_row() {
        let _home = isolated_home();
        let _restore = RestoreEmptyModels;
        let stated = Model::from_spec(CONTEXT_SPEC).unwrap().context_window + 1;
        write_limits("anthropic", None, Some((CONTEXT_ID, stated)));
        install_model_window(CONTEXT_SPEC, Some(stated - 1));
        let model = Model::from_spec(CONTEXT_SPEC).unwrap();
        assert_eq!(model.context_window, stated - 1, "{ENTRY_BEATS_ROW}");
    }

    #[test]
    fn a_row_beats_a_provider_entry() {
        let _home = isolated_home();
        let _restore = RestoreEmptyModels;
        let before = Model::from_spec(CONTEXT_SPEC).unwrap().context_window;
        write_limits("anthropic", None, Some((CONTEXT_ID, before + 1)));
        install_model_window("anthropic", Some(before - 1));
        let model = Model::from_spec(CONTEXT_SPEC).unwrap();
        assert_eq!(
            model.context_window,
            before + 1,
            "{ROW_BEATS_PROVIDER_ENTRY}"
        );
    }

    #[test]
    fn a_provider_entry_beats_the_ceiling() {
        let _home = isolated_home();
        let _restore = RestoreEmptyModels;
        let before = Model::from_spec(CONTEXT_SPEC).unwrap().context_window;
        maki_config::install_model_settings(
            Some(before / 2),
            BTreeMap::from([("anthropic".to_string(), model_window(Some(before - 1)))]),
        );
        let model = Model::from_spec(CONTEXT_SPEC).unwrap();
        assert_eq!(
            model.context_window,
            before - 1,
            "{PROVIDER_ENTRY_BEATS_CEILING}"
        );
    }

    /// A window written for one large model must not hand a smaller one a limit
    /// it cannot serve, so the entry for the provider only lowers.
    #[test]
    fn a_provider_entry_only_lowers_the_window() {
        let _home = isolated_home();
        let _restore = RestoreEmptyModels;
        let before = Model::from_spec(CONTEXT_SPEC).unwrap().context_window;

        install_model_window("anthropic", Some(before.saturating_add(1)));
        let raised = Model::from_spec(CONTEXT_SPEC).unwrap();
        assert_eq!(
            raised.context_window, before,
            "{PROVIDER_ENTRY_ONLY_LOWERS}"
        );

        install_model_window("anthropic", Some(before - 1));
        let lowered = Model::from_spec(CONTEXT_SPEC).unwrap();
        assert_eq!(
            lowered.context_window,
            before - 1,
            "{PROVIDER_ENTRY_ONLY_LOWERS}"
        );
    }

    #[test]
    fn a_provider_ceiling_replaces_the_global_one() {
        let _home = isolated_home();
        let _restore = RestoreEmptyModels;
        let before = Model::from_spec(CONTEXT_SPEC).unwrap().context_window;
        maki_config::install_model_settings(Some(1), BTreeMap::new());
        write_limits("anthropic", Some(before), None);
        let model = Model::from_spec(CONTEXT_SPEC).unwrap();
        assert_eq!(model.context_window, before, "{PROVIDER_REPLACES_GLOBAL}");
    }

    #[test]
    fn the_global_ceiling_caps_a_model_with_no_row() {
        let _home = isolated_home();
        let _restore = RestoreEmptyModels;
        let before = Model::from_spec(CONTEXT_SPEC).unwrap().context_window;
        let ceiling = before / 2;
        maki_config::install_model_settings(Some(ceiling), BTreeMap::new());
        let model = Model::from_spec(CONTEXT_SPEC).unwrap();
        assert_eq!(model.context_window, ceiling, "{CEILING_CAPS}");
    }

    #[test]
    fn a_local_endpoint_ignores_its_model_row() {
        let _home = isolated_home();
        let model_id = "served-window";
        let served = 131_072;
        model_registry::set_known_models(
            "ollama",
            vec![ModelInfo {
                context_window: Some(served),
                ..ModelInfo::id_only(model_id.to_string())
            }],
        );
        write_limits("ollama", Some(8_192), Some((model_id, 999_999)));
        let model = Model::from_spec(&format!("ollama/{model_id}")).unwrap();
        assert_eq!(model.context_window, 8_192, "{LOCAL_IGNORES_ROW}");
        model_registry::set_known_models("ollama", Vec::new());
    }

    #[test]
    fn context_model_writes_the_row_and_default_removes_it() {
        let _home = isolated_home();
        let before = Model::from_spec(CONTEXT_SPEC).unwrap().context_window;
        maki_config::providers::set_model_context_window(CONTEXT_SPEC, Some(1_234)).unwrap();
        let written = Model::from_spec(CONTEXT_SPEC).unwrap();
        assert_eq!(written.context_window, 1_234, "{ROW_WINS}");
        maki_config::providers::set_model_context_window(CONTEXT_SPEC, None).unwrap();
        let cleared = Model::from_spec(CONTEXT_SPEC).unwrap();
        assert_eq!(cleared.context_window, before, "{ROW_WINS}");
    }

    #[test_case(ModelPricing::ZERO, true                                  ; "unpriced")]
    #[test_case(ModelPricing::per_million(3.00, 15.00, 3.75, 0.30), true  ; "cheaper_cache_reads")]
    #[test_case(ModelPricing::per_million(3.00, 15.00, 0.0, 3.00), false  ; "full_rate_cache_reads")]
    fn cached_input_discount_comes_from_the_rates(pricing: ModelPricing, expected: bool) {
        assert_eq!(pricing.discounts_cached_input(), expected);
    }

    /// "We could not read a price" must never reach the picker as "free", so
    /// only an explicit zero from discovery sets the flag.
    #[test_case(Some(ModelPricing::ZERO), true  ; "explicit_zero_is_free")]
    #[test_case(Some(PAID_PRICING),       false ; "priced_is_not_free")]
    #[test_case(None,                     false ; "unknown_price_is_not_free")]
    fn discovered_pricing_decides_free(pricing: Option<ModelPricing>, expected: bool) {
        let model_id = "test-discovered-free-model";
        model_registry::set_known_models(
            "ollama",
            vec![ModelInfo {
                pricing,
                ..ModelInfo::id_only(model_id.to_string())
            }],
        );

        let model = Model::from_base(ProviderRegistry::get("ollama").unwrap(), "ollama", model_id);
        assert_eq!(model.is_free(), expected, "{FREE_MEANS_A_KNOWN_ZERO}");
    }

    /// The tri-state is the public one: a plugin has to be able to tell a `$0`
    /// model from one nothing ever priced, which the boolean collapses.
    #[test_case("zai/glm-4.7-flash",                   Some(true)  ; "curated_zero_is_free")]
    #[test_case(SCHEDULED_SPEC,                        Some(false) ; "priced_is_not_free")]
    #[test_case(UNPRICED_SCHEDULED_SPEC,               None        ; "no_price_table_is_unknown")]
    fn free_separates_zero_from_unknown(spec: &str, expected: Option<bool>) {
        register_scheduled();
        assert_eq!(Model::from_spec(spec).unwrap().free(), expected);
    }

    fn register_scheduled() {
        register_bundled(
            json!({
                "slug": SCHEDULED_SLUG,
                "display_name": "Scheduled",
                "codec": "openai",
                "family": "generic",
                "accepts_arbitrary_models": false,
                "pricing_schedule": { "windows": [[0, 24]], "multiplier": SURCHARGE },
                "models": [{
                    "prefixes": [SCHEDULED_MODEL],
                    "tier": "strong",
                    "supports_vision": false,
                    "pricing": { "input": 0.5, "output": 2.0, "cache_write": 0.0, "cache_read": 0.0 },
                }],
            }),
            SCHEDULED_HOST,
        );
    }

    /// The only test that sees the schedule travel from a declaration into a
    /// real bill. `list_cost` must stay at the table price, because it
    /// re-prices old turns and nobody knows what hour those ran at.
    #[test]
    fn a_declared_schedule_bills_its_surcharge_on_top_of_the_table() {
        register_scheduled();
        let model = Model::from_spec(SCHEDULED_SPEC).unwrap();

        let list = model.list_cost(&INPUT_ONLY, false).unwrap();
        let table_price = INPUT_ONLY.input as f64 * model.pricing.input / PER_MILLION;
        assert!(
            (list - table_price).abs() < EPSILON,
            "list_cost {list} must be the table price {table_price}, surcharge free"
        );

        let billed = model.billed_cost(&INPUT_ONLY, false).unwrap();
        assert!(
            (billed - list * SURCHARGE).abs() < EPSILON,
            "billed {billed} is not {list} with the {SURCHARGE}x surcharge"
        );
    }

    /// A schedule must not turn "no price" into "$0.000". Callers hide `None`,
    /// and any multiple of nothing is still nothing. A free model billing us
    /// zero lands in the same place, which is where it has always been.
    #[test]
    fn unpriced_models_stay_unpriced_under_a_schedule() {
        register_scheduled();
        let model = Model::from_spec(UNPRICED_SCHEDULED_SPEC).unwrap();
        let free = TokenUsage {
            cost: Some(0.0),
            ..INPUT_ONLY
        };
        assert!(model.pricing.is_zero());
        assert_eq!(model.list_cost(&INPUT_ONLY, false), None);
        assert_eq!(model.billed_cost(&INPUT_ONLY, false), None);
        assert_eq!(model.billed_cost(&free, false), None);
    }

    /// Every later total is rebuilt from what was stored, so storing a turn must
    /// not shuffle the counters, invent one, or drop the cost.
    #[test]
    fn billed_stores_every_counter_and_the_cost() {
        assert_eq!(
            COUNTERS.billed(Some(RECORDED_COST)),
            StoredTokenUsage {
                input: COUNTERS.input,
                output: COUNTERS.output,
                cache_creation: COUNTERS.cache_creation,
                cache_read: COUNTERS.cache_read,
                cost: Some(RECORDED_COST),
                subsidised_list_cost: None,
            }
        );
        assert_eq!(COUNTERS.billed(None).cost, None);
    }

    /// Twice [`FALLBACK_MAX_THINKING_BUDGET`], so a declared window and a
    /// missing one land on the same ceiling.
    const ROOMY_OUTPUT: u32 = 65_536;
    /// Halves to 1024, the floor, so every level collapses onto it.
    const TINY_OUTPUT: u32 = 2_048;
    /// 10% to 100% of 32k.
    const CEILING_BUDGETS: [u32; 6] = [3_276, 6_553, 13_107, 19_660, 26_214, 32_768];
    const LADDER: [&str; 8] = [
        "off", "adaptive", "minimal", "low", "medium", "high", "xhigh", "max",
    ];

    /// `default` follows `adaptive`, and falls back to after `off` where a
    /// provider sends one fixed level and so offers no `adaptive` row.
    fn with_default<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
        let mut names: Vec<&'a str> = names.into_iter().collect();
        if names.is_empty() {
            return names;
        }
        let after = names
            .iter()
            .position(|name| *name == THINKING_ADAPTIVE)
            .or_else(|| names.iter().position(|name| *name == THINKING_OFF))
            .map_or(0, |at| at + 1);
        names.insert(after, THINKING_DEFAULT);
        names
    }

    fn ladder_model(support: ThinkingSupport, max_output_tokens: Option<u32>) -> Model {
        Model {
            id: "test-model".into(),
            provider: Arc::from("anthropic"),
            tier: ModelTier::Medium,
            family: ModelFamily::Claude,
            supports_tool_examples_override: None,
            thinking_override: Some(support),
            supports_vision_override: None,
            supports_fast_override: None,
            pricing: ModelPricing::default(),
            subsidised_by: None,
            discovered_free: false,
            max_output_tokens,
            turn_output_tokens: None,
            sources: FactSources::default(),
            context_window: 200_000,
            thinking_fields: None,
        }
    }

    #[test_case(None, Some(false), false ; "discovery_after_build_turns_vision_off")]
    #[test_case(None, Some(true), true ; "discovery_after_build_keeps_vision_on")]
    #[test_case(Some(true), Some(false), true ; "override_outranks_discovery")]
    fn vision_follows_discovery_under_the_models_own_slug(
        declared: Option<bool>,
        discovered: Option<bool>,
        expected: bool,
    ) {
        let slug = format!("vision-late-discovery-{declared:?}-{discovered:?}");
        let model = Model {
            provider: Arc::from(slug.as_str()),
            family: ModelFamily::Gpt,
            supports_vision_override: declared,
            ..ladder_model(ThinkingSupport::Yes, Some(ROOMY_OUTPUT))
        };
        model_registry::set_known_models(
            &slug,
            vec![ModelInfo {
                supports_vision: discovered,
                ..ModelInfo::id_only(model.id.clone())
            }],
        );
        assert_eq!(model.supports_vision(), expected);
    }

    /// The Lua picker draws its rows straight from this list, so the shape is
    /// the contract: no thinking means no rows, and a model that refuses to
    /// turn thinking off never offers `off`.
    #[test_case(ThinkingSupport::No, &[] ; "no_support_no_rows")]
    #[test_case(ThinkingSupport::Yes, &LADDER ; "the_whole_ladder")]
    #[test_case(ThinkingSupport::Required, &LADDER[1..] ; "required_thinking_drops_off")]
    fn thinking_options_list_what_the_model_accepts(support: ThinkingSupport, expected: &[&str]) {
        let options = ladder_model(support, Some(ROOMY_OUTPUT)).thinking_options();
        let names: Vec<&str> = options.iter().map(|option| option.name).collect();
        assert_eq!(names, expected);
    }

    #[test]
    fn thinking_options_drop_off_where_the_model_thinks_by_default() {
        let model = Model {
            id: "claude-opus-5.5".into(),
            ..ladder_model(ThinkingSupport::Yes, Some(ROOMY_OUTPUT))
        };

        let options = model.thinking_options();
        let names: Vec<&str> = options.iter().map(|option| option.name).collect();
        assert_eq!(names, &LADDER[1..]);
    }

    /// `adaptive` promises that the API picks the depth, so a provider that
    /// sends one fixed level for it must not offer the row. A slug nothing
    /// describes keeps it, since nobody said otherwise. The last argument is
    /// what the wire makes of a request with no reasoning field in it, which is
    /// what decides the `default` row.
    #[test_case("anthropic", true, true ; "api_with_an_adaptive_mode_offers_it")]
    #[test_case("xai", false, false ; "fixed_level_drops_it")]
    #[test_case("no-such-provider", true, false ; "undescribed_provider_offers_it")]
    fn thinking_options_offer_adaptive_only_where_the_api_decides(
        provider: &str,
        offered: bool,
        omission_is_off: bool,
    ) {
        let model = Model {
            provider: Arc::from(provider),
            ..ladder_model(ThinkingSupport::Yes, Some(ROOMY_OUTPUT))
        };

        let options = model.thinking_options();
        let names: Vec<&str> = options.iter().map(|option| option.name).collect();
        let expected: Vec<&str> = LADDER
            .into_iter()
            .filter(|name| offered || *name != THINKING_ADAPTIVE)
            .collect();
        let expected = if omission_is_off {
            expected
        } else {
            with_default(expected)
        };
        assert_eq!(names, expected);
    }

    /// A wire that reads a missing reasoning field as no thinking sends
    /// `default` as `adaptive`, so listing the two would offer the same request
    /// twice. It is not only the `anthropic` slug: Copilot serves Claude over
    /// the same wire, and Google thinks only when the request says so.
    #[test_case("anthropic", false ; "anthropic_messages")]
    #[test_case("copilot", false ; "copilot_messages_endpoint")]
    #[test_case("google", false ; "google")]
    #[test_case("ollama", true ; "ollama_sends_no_field")]
    #[test_case("openai", true ; "openai_sends_no_field")]
    fn thinking_options_hide_default_where_omission_is_off(provider: &str, listed: bool) {
        let model = Model {
            provider: Arc::from(provider),
            ..ladder_model(ThinkingSupport::Yes, Some(ROOMY_OUTPUT))
        };
        let listed_row = model
            .thinking_options()
            .iter()
            .any(|option| option.name == THINKING_DEFAULT);
        assert_eq!(listed_row, listed);
    }

    /// Each provider's own word on what it sends for `adaptive`, the levels
    /// `effort_str` renders for the same models.
    #[test_case("anthropic/claude-sonnet-4-5", None ; "anthropic_decides")]
    #[test_case("google/gemini-2.5-pro", None ; "google_decides")]
    #[test_case("llama-cpp/default", None ; "llama_cpp_decides")]
    #[test_case("openai/gpt-5.6-terra", Some(Effort::Medium) ; "openai_sends_medium")]
    #[test_case("ollama/qwen3", Some(Effort::Medium) ; "ollama_sends_medium")]
    #[test_case("xai/grok-4.6", Some(Effort::High) ; "xai_sends_high")]
    #[test_case("zai/glm-5.3", Some(Effort::High) ; "zai_sends_high")]
    fn adaptive_effort_is_the_level_the_provider_sends(spec: &str, expected: Option<Effort>) {
        assert_eq!(Model::from_spec(spec).unwrap().adaptive_effort(), expected);
    }

    #[test_case(ThinkingSupport::No, &[] ; "no_support_no_rows")]
    #[test_case(ThinkingSupport::Yes, &NATIVE_LADDER ; "declared_names_only")]
    #[test_case(ThinkingSupport::Required, &NATIVE_LADDER[1..] ; "required_thinking_drops_off")]
    fn thinking_options_use_declared_levels(support: ThinkingSupport, expected: &[&str]) {
        let mut model = ladder_model(support, Some(ROOMY_OUTPUT));
        model.provider = Arc::from("llama-cpp");
        model.thinking_fields = Some(Box::new(
            serde_json::from_value(json!({
                "off": {"reasoning_effort": "none"},
                "adaptive": {"reasoning_effort": "medium"},
                "low": {"reasoning_effort": "low"},
                "medium": {"reasoning_effort": "medium"},
                "xhigh": {"reasoning_effort": "xhigh"},
            }))
            .unwrap(),
        ));

        let options = model.thinking_options();
        let names: Vec<&str> = options.iter().map(|option| option.name).collect();
        assert_eq!(names, with_default(expected.iter().copied()));
        assert!(options.iter().all(|option| option.tokens.is_none()));
    }

    #[test]
    fn thinking_options_name_the_row_each_level_sends() {
        model_registry::set_known_models(
            "ollama",
            vec![ModelInfo {
                supports_thinking: Some(true),
                effort: Some(ModelEffort {
                    supported: vec![Effort::Low, Effort::Medium],
                    send_off: Some(true),
                }),
                ..ModelInfo::id_only("two-levels".into())
            }],
        );
        let options = Model::from_spec("ollama/two-levels")
            .unwrap()
            .thinking_options();
        let rows: Vec<(&str, &str)> = options.iter().map(|o| (o.name, o.sends)).collect();
        assert_eq!(
            rows,
            [
                ("off", "off"),
                (THINKING_DEFAULT, THINKING_DEFAULT),
                ("minimal", "low"),
                ("low", "low"),
                ("medium", "medium"),
                ("high", "medium"),
                ("xhigh", "medium"),
                ("max", "medium"),
            ]
        );
    }

    /// The badge follows a provider's fixed dialect too, not only discovery.
    #[test_case("zai/glm-5.3", Effort::Low, Effort::High ; "below_the_lowest_takes_the_lowest")]
    #[test_case("zai/glm-5.3", Effort::Max, Effort::XHigh ; "above_the_top_takes_the_top")]
    #[test_case("anthropic/claude-sonnet-4-5", Effort::Low, Effort::Low ; "an_api_that_takes_it_keeps_it")]
    fn shown_is_the_level_the_provider_sends(spec: &str, picked: Effort, sent: Effort) {
        let model = Model::from_spec(spec).unwrap();
        assert_eq!(
            ThinkingConfig::Effort(picked).shown(&model),
            ThinkingConfig::Effort(sent)
        );
    }

    #[test_case(json!({}) ; "empty_fields")]
    #[test_case(json!({"off": {"enable_thinking": false}}) ; "off_only_fields")]
    fn thinking_options_without_declared_levels_keep_budget_fallback(fields: Value) {
        let mut model = ladder_model(ThinkingSupport::Yes, Some(ROOMY_OUTPUT));
        model.provider = Arc::from("llama-cpp");
        let expected = model.thinking_options();
        model.thinking_fields = Some(Box::new(serde_json::from_value(fields).unwrap()));
        assert_eq!(model.thinking_options(), expected);
    }

    #[test_case(ThinkingSupport::No, &[] ; "unsupported")]
    #[test_case(ThinkingSupport::Yes, &TOGGLE_LADDER ; "toggle_modes_only")]
    #[test_case(ThinkingSupport::Required, &TOGGLE_LADDER[1..] ; "required_toggle_omits_off")]
    fn thinking_options_for_toggle_fields_have_no_effort_budgets(
        support: ThinkingSupport,
        expected: &[&str],
    ) {
        let mut model = ladder_model(support, Some(ROOMY_OUTPUT));
        model.provider = Arc::from("llama-cpp");
        model.thinking_fields = Some(Box::new(
            serde_json::from_value(json!({
                "off": {"enable_thinking": false},
                "adaptive": {"enable_thinking": true}
            }))
            .unwrap(),
        ));

        let options = model.thinking_options();
        let names: Vec<&str> = options.iter().map(|option| option.name).collect();
        assert_eq!(names, with_default(expected.iter().copied()));
        assert!(options.iter().all(|option| option.tokens.is_none()));
    }

    #[test_case(json!({"high": {"reasoning_effort": "high"}}), "high" ; "fallback_level_not_declared")]
    #[test_case(json!({"medium": {"reasoning_effort": "xhigh"}}), "medium" ; "matching_name_has_a_different_fragment")]
    fn partial_thinking_fields_keep_adaptive_as_a_separate_choice(fields: Value, level: &str) {
        let mut model = ladder_model(ThinkingSupport::Yes, Some(ROOMY_OUTPUT));
        model.provider = Arc::from("ollama");
        model.thinking_fields = Some(Box::new(serde_json::from_value(fields).unwrap()));

        let options = model.thinking_options();
        let names: Vec<&str> = options.iter().map(|option| option.name).collect();
        assert_eq!(
            names,
            with_default([THINKING_OFF, THINKING_ADAPTIVE, level])
        );
        assert_eq!(
            ThinkingConfig::Adaptive.shown(&model),
            ThinkingConfig::Adaptive
        );
    }

    /// The numbers are [`Effort::budget`]'s, so what this pins is which ceiling
    /// the ladder hands it: the declared window, the fallback when there is
    /// none, and the floor when the window is too small to split.
    #[test_case(Some(ROOMY_OUTPUT), CEILING_BUDGETS ; "declared_ceiling")]
    #[test_case(None, CEILING_BUDGETS ; "missing_ceiling_falls_back")]
    #[test_case(Some(TINY_OUTPUT), [MIN_THINKING_BUDGET; 6] ; "tiny_ceiling_collapses_onto_the_floor")]
    fn thinking_options_resolve_budgets_against_the_ceiling(
        max_output_tokens: Option<u32>,
        levels: [u32; 6],
    ) {
        let tokens: Vec<Option<u32>> = ladder_model(ThinkingSupport::Yes, max_output_tokens)
            .thinking_options()
            .into_iter()
            .map(|option| option.tokens)
            .collect();
        let expected: Vec<Option<u32>> = [None, None].into_iter().chain(levels.map(Some)).collect();
        assert_eq!(tokens, expected);
    }

    /// A subsidy zeroes the bill while the list price stays visible as a
    /// reference, so "covered by the subscription" and "free" read apart.
    #[test]
    fn subsidised_pricing_bills_zero_and_keeps_the_list_price() {
        register_scheduled();
        let mut model = Model::from_spec(UNPRICED_SCHEDULED_SPEC).unwrap();
        model.pricing = PAID_PRICING;
        model.subsidised_by = Some(Arc::from("Max"));
        let list = model.list_cost(&INPUT_ONLY, false).unwrap();
        assert!(list > 0.0);
        assert_eq!(model.billed_cost(&INPUT_ONLY, false), Some(0.0));
        assert_eq!(model.subsidised_list_cost(&INPUT_ONLY, false), Some(list));
        assert_eq!(model.subsidy_source(), Some("Max"));
    }

    /// A subsidy must not turn "no price table" into a false `$0.000`: with
    /// zero rates there is nothing to reference, so both costs stay `None`.
    #[test]
    fn subsidised_but_unpriced_model_stays_unpriced() {
        register_scheduled();
        let mut model = Model::from_spec(UNPRICED_SCHEDULED_SPEC).unwrap();
        assert!(model.pricing.is_zero());
        model.subsidised_by = Some(Arc::from("Max"));
        assert_eq!(model.billed_cost(&INPUT_ONLY, false), None);
        assert_eq!(model.subsidised_list_cost(&INPUT_ONLY, false), None);
    }

    /// An ordinary metered model has no list-price reference to show; the
    /// figure only appears next to a subsidised `$0` bill.
    #[test]
    fn metered_model_has_no_subsidised_list_cost() {
        register_scheduled();
        let model = Model::from_spec(SCHEDULED_SPEC).unwrap();
        assert!(model.billed_cost(&INPUT_ONLY, false).is_some());
        assert_eq!(model.subsidised_list_cost(&INPUT_ONLY, false), None);
        assert_eq!(model.subsidy_source(), None);
    }

    #[test_case(json!({ "supported": ["high", "bogus", 1, null, "LOW", "low", "none"] }), &[Effort::Low, Effort::High] ; "unknown_names_dropped_and_sorted")]
    #[test_case(json!({ "supported": ["none", "bogus"] }), &[] ; "only_unknown_names_leave_it_empty")]
    #[test_case(json!({}), &[] ; "absent_is_empty")]
    fn model_effort_keeps_the_known_levels_in_order(authored: Value, expected: &[Effort]) {
        let effort: ModelEffort = serde_json::from_value(authored).unwrap();
        assert_eq!(effort.supported, expected);
    }

    #[test]
    fn model_effort_refuses_an_unknown_key() {
        assert!(serde_json::from_value::<ModelEffort>(json!({ "sendoff": true })).is_err());
    }

    /// Snapped once, against the levels the model listed, falling back to
    /// the declared ones when it listed none.
    #[test_case(&[Effort::High, Effort::XHigh], ThinkingConfig::Effort(Effort::XHigh), Some("xhigh") ; "listed_xhigh_passes_through")]
    #[test_case(&[Effort::High, Effort::XHigh], ThinkingConfig::Effort(Effort::Max), Some("xhigh") ; "max_snaps_to_listed_xhigh")]
    #[test_case(&[Effort::Minimal, Effort::Low], ThinkingConfig::Adaptive, Some("low") ; "declared_adaptive_snaps_into_listed")]
    #[test_case(&[], ThinkingConfig::Effort(Effort::XHigh), Some("high") ; "nothing_listed_inherits_declared")]
    fn refined_dialect_snaps_against_the_listed_levels(
        supported: &[Effort],
        thinking: ThinkingConfig,
        expected: Option<&str>,
    ) {
        let effort = ModelEffort {
            supported: supported.to_vec(),
            send_off: None,
        };
        let model = ladder_model(ThinkingSupport::Yes, None);
        assert_eq!(
            thinking.effort_str(&effort.refine(&dialect::PREFER_HIGH), &model),
            expected
        );
    }

    #[test_case(&dialect::PREFER_HIGH, Some(true), Some(dialect::OFF) ; "send_off_sends_none")]
    #[test_case(&dialect::CODING_PLAN, Some(false), None ; "no_send_off_silences_a_declared_opt_out")]
    #[test_case(&dialect::CODING_PLAN, None, Some(dialect::OFF) ; "absent_inherits_the_declared_opt_out")]
    #[test_case(&dialect::PREFER_HIGH, None, None ; "absent_inherits_no_opt_out")]
    fn refined_dialect_maps_send_off(
        declared: &EffortDialect<'static>,
        send_off: Option<bool>,
        expected: Option<&str>,
    ) {
        let effort = ModelEffort {
            supported: Vec::new(),
            send_off,
        };
        let model = ladder_model(ThinkingSupport::Yes, None);
        assert_eq!(
            ThinkingConfig::Off.effort_str(&effort.refine(declared), &model),
            expected
        );
    }
}
