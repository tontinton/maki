use std::sync::{Arc, LazyLock, Mutex};

use maki_config::providers::{
    ModelDef, Protocol, ProviderDef, ProvidersConfig, ThinkingFields, resolve_api_key_env,
    resolve_base_url, resolve_protocol,
};
use maki_storage::blocking;
use serde_json::{Map, Value, json};
use tracing::warn;

use super::anthropic::shared;
use super::catalog;
use super::codec::{CodecOptions, protocol_spec};
use super::{KeyPool, ResolvedAuth};
use crate::AgentError;
use crate::model::{
    FactSource, FactSources, FastPricing, Model, ModelEntry, ModelInfo, ModelPricing, ModelTier,
};
use crate::model_registry::{self, DeclaredTiers};
use crate::provider::{ModelBatch, Provider, ProviderStatus};
use crate::providers::Timeouts;
use crate::spec::{ProviderRegistry, ProviderSpec};
use crate::types::Effort;

const THINKING_FIELD: &str = "thinking";
const EFFORT_FIELD: &str = "reasoning_effort";
/// The levels every `reasoning_effort` API knows. The others go out as the
/// nearest of these.
const PINNED_LEVELS: [Effort; 3] = [Effort::Low, Effort::Medium, Effort::High];

/// What an `openai` model without `thinking_fields` spells, which is what the
/// chat path sent before the fields existed. GLM and Kimi style gateways reason
/// unless told otherwise, and this is how they are told. The model carries it
/// as its own fields, so the codec's one thinking pass sends it and a config
/// that declares fields replaces it wholesale.
static UNDECLARED_THINKING_FIELDS: LazyLock<ThinkingFields> = LazyLock::new(|| ThinkingFields {
    off: json!({THINKING_FIELD: {"type": "disabled"}})
        .as_object()
        .cloned(),
    ..ThinkingFields::default()
});

/// What an `openai` model sends when its entry says that it thinks, with
/// `supports_thinking` or `requires_thinking`, and no more. Without the effort
/// the server falls back to its own default, so the level the user picked would
/// vanish without a trace.
static PINNED_THINKING_FIELDS: LazyLock<ThinkingFields> = LazyLock::new(|| ThinkingFields {
    levels: PINNED_LEVELS
        .into_iter()
        .map(|level| {
            let effort = Value::from(level.as_str());
            (level, Map::from_iter([(EFFORT_FIELD.to_owned(), effort)]))
        })
        .collect(),
    ..UNDECLARED_THINKING_FIELDS.clone()
});

/// The thinking field in `body` that maki added on its own, which is ours to
/// drop when a gateway refuses it. Whatever a user or a plugin put there goes
/// out as they wrote it.
pub(crate) fn undeclared_thinking_key(model: &Model, body: &Value) -> Option<&'static str> {
    let fields = model.thinking_fields.as_deref()?;
    if fields != &*UNDECLARED_THINKING_FIELDS && fields != &*PINNED_THINKING_FIELDS {
        return None;
    }
    [THINKING_FIELD, EFFORT_FIELD].into_iter().find(|key| {
        body.get(key).is_some_and(|sent| {
            fields
                .off
                .iter()
                .chain(fields.levels.values())
                .any(|fragment| fragment.get(*key) == Some(sent))
        })
    })
}

/// Built-in and plugin slugs win in `from_spec` and `create`, so every custom
/// path skips them. Ask the spec registry, not `builtin_provider`, which
/// leaves out the `opencode` slugs and would let an entry shadow them.
fn is_builtin_slug(slug: &str) -> bool {
    ProviderRegistry::get(slug).is_some()
}

pub fn base_spec(slug: &str) -> Option<&'static ProviderSpec> {
    let config = ProvidersConfig::load();
    Some(protocol_spec(config.get(slug)?.protocol?))
}

/// Whether [`base_spec`] answers for `slug`, for a caller past startup: a
/// broken `providers.toml` reads as no entry instead of exiting.
pub(crate) fn is_declared(slug: &str) -> bool {
    ProvidersConfig::load_or_default()
        .get(slug)
        .is_some_and(|def| def.protocol.is_some())
}

fn unknown_provider(slug: &str) -> AgentError {
    AgentError::Config {
        message: format!("unknown custom provider '{slug}'"),
    }
}

pub fn create(slug: &str, timeouts: Timeouts) -> Result<Box<dyn Provider>, AgentError> {
    let config = ProvidersConfig::load();
    let def = config.get(slug).ok_or_else(|| unknown_provider(slug))?;
    let pool = KeyPool::resolve(slug, &resolve_api_key_env(slug, Some(def)))?;
    create_from(slug, def, &pool, timeouts)
}

/// The provider for an entry already read from `providers.toml`, on a key
/// already resolved for it, so discovery probes with the key it checked.
fn create_from(
    slug: &str,
    def: &ProviderDef,
    pool: &KeyPool,
    timeouts: Timeouts,
) -> Result<Box<dyn Provider>, AgentError> {
    let protocol = def.protocol.ok_or_else(|| unknown_provider(slug))?;
    let resolved = ResolvedAuth::bearer(slug, pool.current())?
        .with_base_url(resolve_base_url(slug, Some(def)));
    let auth = Arc::new(Mutex::new(resolved));

    // No `base_url`: the auth above already put the configured origin in
    // `auth.base_url`, which outranks anything the config could carry here, so
    // restating it would be the same string twice. The slug is what matters,
    // since that is how the compat layer finds `<SLUG>_BASE_URL` at all.
    let options = CodecOptions::new(protocol, slug.to_owned());
    Ok(super::codec::build(options, auth, timeouts))
}

pub fn lookup_model(slug: &str, model_id: &str) -> Option<Model> {
    if is_builtin_slug(slug) {
        return None;
    }
    let config = ProvidersConfig::load();
    let def = config.get(slug)?;
    let base = protocol_spec(def.protocol?);
    Some(model_from_def(def, base, slug, model_id))
}

/// The model id to price a subsidised-but-unpriced model from the Anthropic
/// catalog under, or `None` when the fallback does not apply. Gated on the
/// base spec the protocol resolved to: only Anthropic-protocol providers serve
/// Anthropic models, so any other base must not get Anthropic catalog rates.
/// `-1m` context variants price the same as their base model.
fn catalog_fallback_id<'a>(
    base: &'static ProviderSpec,
    pricing: &ModelPricing,
    subsidised: bool,
    model_id: &'a str,
) -> Option<&'a str> {
    (pricing.is_zero() && subsidised && base.slug == super::anthropic::SLUG)
        .then(|| shared::strip_long_context(model_id))
}

/// A `providers.toml` model as the row every declaration becomes. An unset
/// pricing key reads as zero once any of them is set.
impl From<&ModelDef> for ModelEntry {
    fn from(def: &ModelDef) -> Self {
        Self {
            prefixes: vec![def.id.clone()],
            tier: def.tier,
            supports_tool_examples: def.supports_tool_examples,
            supports_thinking: def.supports_thinking,
            requires_thinking: def.requires_thinking.unwrap_or(false),
            supports_vision: def.supports_vision,
            supports_deferred_tools: None,
            max_output_tokens: def.max_output_tokens,
            context_window: def.context_window,
            pricing: def.has_pricing().then(|| ModelPricing {
                input: def.pricing_input.unwrap_or(0.0),
                output: def.pricing_output.unwrap_or(0.0),
                cache_write: def.pricing_cache_write.unwrap_or(0.0),
                cache_read: def.pricing_cache_read.unwrap_or(0.0),
                fast: def.has_fast_pricing().then(|| FastPricing {
                    input: def.pricing_fast_input.unwrap_or(0.0),
                    output: def.pricing_fast_output.unwrap_or(0.0),
                }),
            }),
            thinking_fields: def.thinking_fields.clone(),
            family: None,
            default: false,
            like: def.like.clone(),
        }
    }
}

/// Build a model from an already-loaded provider definition so tier resolution
/// and id lookup can share one `providers.toml` read instead of loading twice.
/// What the entry leaves out, discovery answers before the base spec does.
fn model_from_def(
    def: &ProviderDef,
    base: &'static ProviderSpec,
    slug: &str,
    model_id: &str,
) -> Model {
    let subsidy_source = def.subsidised_by.as_deref();
    let mut row = def
        .models
        .iter()
        .find(|m| m.id == model_id)
        .map(ModelEntry::from)
        .unwrap_or_default();
    let discovered = model_registry::discovered(slug, model_id);
    let discovered = discovered.as_ref();
    // What the endpoint says it serves outranks the row `like` borrows from.
    let vision_source = match fill(
        &mut row.supports_vision,
        discovered.and_then(|d| d.supports_vision),
    ) {
        FactSource::Default => FactSource::Like,
        source => source,
    };
    if !row.inherit_like() {
        warn!(
            slug,
            model = model_id,
            like = row.like.as_deref(),
            "like names no model Maki knows, ignoring"
        );
    }
    let max_output_source = fill(
        &mut row.max_output_tokens,
        discovered.and_then(|d| d.max_output_tokens),
    );
    // Same precedence as the builtin path ([`Model::from_base`]): the `-1m`
    // suffix only stands in for a window nothing more specific reported, so a
    // proxy that answers /v1/models with its real cap still wins. Without this
    // arm a -1m variant on a custom Anthropic slug (cliproxy on Claude Max)
    // would read back as the 200K protocol default.
    let context_source = fill(
        &mut row.context_window,
        discovered.and_then(|d| d.context_window),
    );
    row.context_window = row
        .context_window
        .or_else(|| shared::long_context_window(model_id));
    let thinking_source = if row.supports_thinking.is_some() || row.thinking_fields.is_some() {
        FactSource::Config
    } else {
        FactSource::Default
    };
    let pinned_thinking = row.supports_thinking == Some(true) || row.requires_thinking;
    // Resolved here rather than left to `Model::supports_thinking`, which would
    // reach the same spec through `custom::base_spec` and so re-read
    // providers.toml on every call, and would answer from whatever the builtin
    // slug discovered for a colliding model id.
    row.supports_thinking = row
        .supports_thinking
        // Spelling out how a model thinks is as good as saying that it does.
        .or_else(|| row.thinking_fields.as_ref().map(|_| true))
        .or(Some(base.supports_thinking));
    // Only the openai chat path merges the fragments into the body: the
    // responses path has no thinking wiring yet, and anthropic and google spell
    // thinking their own way. Anywhere else they would vanish without a trace.
    row.thinking_fields = match row.thinking_fields.take() {
        Some(fields) if def.protocol == Some(Protocol::Openai) => Some(fields),
        Some(_) => {
            warn!(
                slug,
                model = model_id,
                protocol = ?def.protocol,
                "thinking_fields only applies to openai-protocol providers, ignoring"
            );
            None
        }
        None if def.protocol == Some(Protocol::Openai) => Some(if pinned_thinking {
            PINNED_THINKING_FIELDS.clone()
        } else {
            UNDECLARED_THINKING_FIELDS.clone()
        }),
        None => None,
    };
    // A subsidised provider (Claude Max via cliproxy) rarely quotes its own
    // rates -- it is free at the point of use -- so fall back to the
    // published list price purely as the reference shown alongside the $0
    // bill.
    let declared_pricing = row.pricing.take();
    let using_discovered_pricing = declared_pricing.is_none();
    let discovered_pricing = discovered.and_then(|d| d.pricing.as_ref());
    let pricing_source = match (&declared_pricing, discovered_pricing) {
        (Some(_), _) => FactSource::Config,
        (None, Some(_)) => FactSource::Discovery,
        (None, None) => FactSource::Default,
    };
    let pricing = declared_pricing
        .or_else(|| discovered_pricing.cloned())
        .unwrap_or_default();
    let list_price = catalog_fallback_id(base, &pricing, subsidy_source.is_some(), model_id)
        .and_then(|base_id| catalog::model_meta_if_available(super::anthropic::SLUG, base_id))
        .and_then(|meta| meta.pricing);
    let pricing_source = if list_price.is_some() {
        FactSource::Catalog
    } else {
        pricing_source
    };
    row.pricing = list_price.or(Some(pricing));
    let mut model = Model {
        subsidised_by: subsidy_source.map(Arc::from),
        discovered_free: using_discovered_pricing
            && discovered_pricing.is_some_and(ModelPricing::is_zero),
        sources: FactSources {
            context_window: context_source,
            max_output_tokens: max_output_source,
            pricing: pricing_source,
            thinking: thinking_source,
            vision: vision_source,
        },
        ..row.to_model(slug, base, model_id.to_string())
    };
    model.apply_configured_context();
    model
}

/// A value the entry states is config. Otherwise discovery fills it, and a
/// value neither gives is left to the protocol default.
fn fill<T>(stated: &mut Option<T>, discovered: Option<T>) -> FactSource {
    if stated.is_some() {
        return FactSource::Config;
    }
    *stated = discovered;
    if stated.is_some() {
        FactSource::Discovery
    } else {
        FactSource::Default
    }
}

/// Specs declared statically in `providers.toml` (no HTTP).
pub fn declared_model_specs() -> Vec<String> {
    declared_specs_from(&ProvidersConfig::load())
}

fn declared_specs_from(config: &ProvidersConfig) -> Vec<String> {
    let mut specs = Vec::new();
    for (slug, def) in &config.providers {
        if is_builtin_slug(slug) {
            continue;
        }
        if resolve_protocol(slug, Some(def)).is_none() {
            continue;
        }
        for m in &def.models {
            specs.push(format!("{slug}/{}", m.id));
        }
    }
    specs
}

/// Models a custom provider can start on: its own `default_model`, then one
/// declared model per tier. Never the protocol's default model, because a local
/// server or proxy rarely serves it. Sorted by slug, since `providers.toml` is a
/// map and startup should pick the same provider every run.
pub fn startup_specs(tiers: &[ModelTier]) -> Vec<String> {
    startup_specs_from(&ProvidersConfig::load(), tiers)
}

fn startup_specs_from(config: &ProvidersConfig, tiers: &[ModelTier]) -> Vec<String> {
    custom_entries(config)
        .into_iter()
        .flat_map(|(slug, def)| {
            let declared = tiers.iter().filter_map(move |&tier| {
                declared_at(def, tier).map(|m| format!("{slug}/{}", m.id))
            });
            def.default_model.clone().into_iter().chain(declared)
        })
        .collect()
}

/// The tier table [`model_registry`] keeps for custom providers. A broken
/// `providers.toml` reads as no declarations rather than exiting.
pub(crate) fn declared_tiers() -> DeclaredTiers {
    declared_tiers_from(&ProvidersConfig::load_or_default())
}

/// The first model declared at a tier wins, as in [`declared_at`].
fn declared_tiers_from(config: &ProvidersConfig) -> DeclaredTiers {
    let mut declared = DeclaredTiers::new();
    for (slug, def) in custom_entries(config) {
        for model in &def.models {
            declared
                .entry(slug.clone())
                .or_default()
                .entry(model.tier)
                .or_insert_with(|| model.id.clone());
        }
    }
    declared
}

/// Custom entries [`lookup_model`] can build a model for. Sorted by slug,
/// because `providers.toml` loads into a `HashMap` and a startup pick must not
/// change from one run to the next.
fn custom_entries(config: &ProvidersConfig) -> Vec<(&String, &ProviderDef)> {
    let mut entries: Vec<_> = config
        .providers
        .iter()
        .filter(|(slug, def)| !is_builtin_slug(slug) && def.protocol.is_some())
        .collect();
    entries.sort_unstable_by_key(|(slug, _)| *slug);
    entries
}

fn declared_at(def: &ProviderDef, tier: ModelTier) -> Option<&ModelDef> {
    def.models.iter().find(|m| m.tier == tier)
}

/// The model to serve for a tier nothing was declared at: the strongest
/// declared tier at or under the request, else the weakest declared. First
/// per tier, like `declared_at`.
fn fallback_declared(def: &ProviderDef, tier: ModelTier) -> Option<&ModelDef> {
    let mut under: Option<&ModelDef> = None;
    for model in &def.models {
        if model.tier > tier {
            continue;
        }
        under = match under {
            Some(held) if held.tier >= model.tier => Some(held),
            _ => Some(model),
        };
    }
    under.or_else(|| def.models.iter().min_by_key(|m| m.tier))
}

/// Outcome of resolving a tier against `providers.toml` in a single read.
#[derive(Debug)]
pub enum TierLookup {
    Model(Model),
    /// Provider exists but declares no model of its own; carries the base
    /// spec so the caller can inherit the base protocol's default lineup.
    NoModelForTier(&'static ProviderSpec),
    Unknown,
}

pub fn resolve_tier(slug: &str, tier: ModelTier) -> TierLookup {
    // Builtins are never overridden through providers.toml (from_spec/create
    // check builtin first); keep the tier path consistent with that.
    if is_builtin_slug(slug) {
        return TierLookup::Unknown;
    }
    let config = ProvidersConfig::load();
    let Some(def) = config.get(slug) else {
        return TierLookup::Unknown;
    };
    let Some(protocol) = def.protocol else {
        return TierLookup::Unknown;
    };
    let base = protocol_spec(protocol);
    if let Some(declared) = declared_at(def, tier) {
        return TierLookup::Model(model_from_def(def, base, slug, &declared.id));
    }
    // A provider that declares no model of its own is taken to mirror the
    // base protocol's lineup, so its default is inherited. One that declares
    // any model serves only what it declares: fall back to the strongest
    // declared tier at or under the request, else the weakest, rather than
    // borrowing an id of the base lineup this gateway may not serve.
    match fallback_declared(def, tier) {
        Some(declared) => TierLookup::Model(model_from_def(def, base, slug, &declared.id)),
        None => TierLookup::NoModelForTier(base),
    }
}

/// Reports each custom provider as one [`ModelBatch`]: a keyless entry as
/// [`ProviderStatus::MissingKey`], a `discover_models` entry with its `/models`
/// answer on top of its declared models, which stay as the fallback when the
/// probe fails, and the rest with their declared models. Entries that need no
/// probe go first, so a slow server holds none of them up. The declared tiers
/// reach the registry from this same read, so tier lookups notice edits to
/// `providers.toml`.
pub async fn discover_models(timeouts: Timeouts, mut emit: impl FnMut(ModelBatch)) {
    let (config, plans) = blocking(move || {
        let config = ProvidersConfig::load();
        let plans: Vec<Discovery> = custom_entries(&config)
            .into_iter()
            .map(|(slug, def)| Discovery::plan(slug, def, timeouts))
            .collect();
        (config, plans)
    })
    .await;
    model_registry::set_declared(declared_tiers_from(&config));
    let mut entries: Vec<_> = custom_entries(&config).into_iter().zip(plans).collect();
    entries.sort_by_key(|((_, def), _)| def.discover_models);
    for ((slug, def), plan) in entries {
        let mut models: Vec<String> = def
            .models
            .iter()
            .map(|m| format!("{slug}/{}", m.id))
            .collect();
        let status = match plan {
            Discovery::MissingKey => {
                models.clear();
                ProviderStatus::MissingKey
            }
            Discovery::Declared => ProviderStatus::Live,
            Discovery::Probe(provider) => match probe(slug, def, provider).await {
                Ok(listed) => {
                    for spec in listed {
                        if !models.contains(&spec) {
                            models.push(spec);
                        }
                    }
                    ProviderStatus::Live
                }
                Err(e) => {
                    warn!(slug, error = %e, "failed to list models for custom provider");
                    ProviderStatus::Failed(format!("{slug}: {e}"))
                }
            },
        };
        emit(ModelBatch {
            provider: slug.clone(),
            models,
            status,
        });
    }
}

/// What discovery does with an entry. Deciding it reads the saved key and
/// `[<slug>.headers]`, so every entry is decided in the blocking job that
/// read `providers.toml`.
enum Discovery {
    MissingKey,
    Declared,
    Probe(Result<Box<dyn Provider>, AgentError>),
}

impl Discovery {
    fn plan(slug: &str, def: &ProviderDef, timeouts: Timeouts) -> Self {
        match KeyPool::resolve(slug, &resolve_api_key_env(slug, Some(def))) {
            Err(_) => Self::MissingKey,
            Ok(_) if !def.discover_models => Self::Declared,
            Ok(pool) => Self::Probe(create_from(slug, def, &pool, timeouts)),
        }
    }
}

async fn probe(
    slug: &str,
    def: &ProviderDef,
    provider: Result<Box<dyn Provider>, AgentError>,
) -> Result<Vec<String>, AgentError> {
    let models = remember_listing(slug, def, provider?.as_ref()).await?;
    Ok(models
        .into_iter()
        .map(|m| format!("{slug}/{}", m.id))
        .collect())
}

/// A headless session never runs [`discover_models`], so it asks here for the
/// one entry it talks to. Only an entry with `discover_models` is listed, like
/// at startup.
pub(crate) async fn discover_entry(slug: &str, provider: &dyn Provider) -> Result<(), AgentError> {
    let owned = slug.to_owned();
    let def = blocking(move || ProvidersConfig::load_or_default().providers.remove(&owned)).await;
    match def.filter(|def| def.discover_models && def.protocol.is_some()) {
        Some(def) => remember_listing(slug, &def, provider).await.map(drop),
        None => Ok(()),
    }
}

async fn remember_listing(
    slug: &str,
    def: &ProviderDef,
    provider: &dyn Provider,
) -> Result<Vec<ModelInfo>, AgentError> {
    let mut models = provider.list_models().await?;
    overlay_declared_tiers(def, &mut models);
    model_registry::set_known_models(slug, models.clone());
    Ok(models)
}

/// Discovery via the openai compat layer never reports tiers, so stored models
/// would only resolve positionally in `spec_for_tier`, shadowing tiers declared
/// in `providers.toml`. Copying declared tiers onto the discovered entries lets
/// the metadata candidate win and keeps declared config authoritative.
fn overlay_declared_tiers(def: &ProviderDef, models: &mut [ModelInfo]) {
    for model in models {
        if let Some(declared) = def.models.iter().find(|m| m.id == model.id) {
            model.tier = Some(declared.tier);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use tokio::sync::mpsc::unbounded_channel;

    use maki_storage::sessions::Effort::{High, Low, Max, Minimal};
    use test_case::test_case;

    use super::super::bearer_value;
    use super::*;
    use crate::model::ModelFamily;
    use crate::test_support::{Canned, Requests, isolated_home, serve};
    use crate::types::{ThinkingConfig, ThinkingFallback};
    use crate::{Message, RequestOptions, StreamResponse};

    const FIELDS_MODEL: &str =
        r#"{"id":"m","thinking_fields":{"high":{"reasoning_effort":"xhigh"}}}"#;
    const PINNED_MODEL: &str = r#"{"id":"m","supports_thinking":true}"#;
    const PINNED_FIELDS_MODEL: &str = r#"{"id":"m","supports_thinking":true,"thinking_fields":{"high":{"reasoning_effort":"xhigh"}}}"#;
    const STARTUP_TIERS: [ModelTier; 2] = [ModelTier::Strong, ModelTier::Medium];
    const PROBED_SLUG: &str = "probed-gw";
    const PROBED_KEY: &str = "sk-probed";
    const PROBED_DECLARED_MODEL: &str = "declared";
    const PROBED_MODELS_PAGE: &[Canned] = &[Canned::json(200, r#"{"data":[{"id":"listed"}]}"#)];

    fn openai_spec() -> &'static ProviderSpec {
        ProviderRegistry::get(super::super::openai::SLUG).unwrap()
    }

    fn anthropic_spec() -> &'static ProviderSpec {
        ProviderRegistry::get(super::super::anthropic::SLUG).unwrap()
    }

    fn openai_def(model_id: &str) -> ProviderDef {
        serde_json::from_str(&format!(
            r#"{{"protocol":"openai","models":[{{"id":"{model_id}"}}]}}"#
        ))
        .unwrap()
    }

    // `opencode` is a builtin whose slug is absent from the `builtin_provider`
    // inventory; the old guard leaked it into the picker, where it then resolved
    // as the builtin and silently dropped the custom model. Listing must skip
    // every builtin slug so a providers.toml entry can never shadow one.
    #[test]
    fn declared_specs_skip_builtin_named_entries_but_keep_custom() {
        let mut config = ProvidersConfig::default();
        config.upsert("opencode".to_string(), openai_def("shadow-model"));
        config.upsert("my-custom".to_string(), openai_def("real-model"));

        let specs = declared_specs_from(&config);
        assert!(
            !specs.iter().any(|s| s.starts_with("opencode/")),
            "builtin slug must be skipped in custom listing: {specs:?}"
        );
        assert!(specs.iter().any(|spec| spec == "my-custom/real-model"));

        // Resolution owns the builtin slug regardless of the providers.toml entry.
        let model = Model::from_spec("opencode/shadow-model").unwrap();
        assert_eq!(model.provider.as_ref(), "opencode");
    }

    #[test_case("[localai]", &[] ; "entry_without_protocol_is_skipped")]
    #[test_case("[openai]\nprotocol = \"openai\"\ndefault_model = \"openai/gpt-5\"", &[] ; "builtin_slug_is_skipped")]
    #[test_case("[local]\nprotocol = \"openai\"\ndiscover_models = true", &[] ; "protocol_default_is_never_guessed")]
    #[test_case(
        "[local]\nprotocol = \"openai\"\ndefault_model = \"local/picked\"\n\
         [[local.models]]\nid = \"small\"\ntier = \"weak\"\n\
         [[local.models]]\nid = \"mid\"\n\
         [[local.models]]\nid = \"big\"\ntier = \"strong\"",
        &["local/picked", "local/big", "local/mid"]
        ; "default_model_then_declared_by_tier"
    )]
    #[test_case(
        "[zeta]\nprotocol = \"openai\"\ndefault_model = \"zeta/z\"\n\
         [alpha]\nprotocol = \"anthropic\"\ndefault_model = \"alpha/a\"",
        &["alpha/a", "zeta/z"]
        ; "providers_come_in_slug_order"
    )]
    fn startup_specs_only_name_models_the_user_declared(toml_src: &str, expected: &[&str]) {
        let config: ProvidersConfig = toml::from_str(toml_src).unwrap();
        assert_eq!(startup_specs_from(&config, &STARTUP_TIERS), expected);
    }

    #[test]
    fn declared_tiers_keep_the_first_model_per_tier() {
        let config: ProvidersConfig = toml::from_str(
            "[local]\nprotocol = \"openai\"\n\
             [[local.models]]\nid = \"first\"\ntier = \"compaction\"\n\
             [[local.models]]\nid = \"second\"\ntier = \"compaction\"\n\
             [[local.models]]\nid = \"big\"\ntier = \"strong\"",
        )
        .unwrap();
        let local = BTreeMap::from([
            (ModelTier::Compaction, "first".to_owned()),
            (ModelTier::Strong, "big".to_owned()),
        ]);
        assert_eq!(
            declared_tiers_from(&config),
            DeclaredTiers::from([("local".to_owned(), local)])
        );
    }

    // A tier nothing was declared at serves the provider's own model - the
    // strongest declared at or under the request - not the base protocol's
    // default, which a single-model gateway does not serve (the 404 this
    // fixes). A provider that declares nothing still inherits the base
    // default, the mirror-the-vendor case.
    #[test]
    fn an_undeclared_tier_serves_the_declared_model() {
        let _home = isolated_home();
        let mut config = ProvidersConfig::default();
        config.upsert("gw".to_string(), openai_def("local-only"));
        config.save().unwrap();

        for tier in [ModelTier::Weak, ModelTier::Strong, ModelTier::Compaction] {
            let model = match resolve_tier("gw", tier) {
                TierLookup::Model(model) => model,
                other => panic!("expected the declared model for {tier}, got {other:?}"),
            };
            assert_eq!(model.id, "local-only");
        }
    }

    #[test]
    fn an_undeclared_tier_stays_at_or_under_the_request() {
        let _home = isolated_home();
        let def = serde_json::from_str(
            r#"{"protocol":"openai","models":[{"id":"small","tier":"weak"},{"id":"big","tier":"strong"}]}"#,
        )
        .unwrap();
        let mut config = ProvidersConfig::default();
        config.upsert("gw".to_string(), def);
        config.save().unwrap();

        let model = match resolve_tier("gw", ModelTier::Medium) {
            TierLookup::Model(model) => model,
            other => panic!("expected a declared model, got {other:?}"),
        };
        assert_eq!(model.id, "small");
        assert_eq!(model.tier, ModelTier::Weak);
    }

    #[test]
    fn a_provider_that_declares_nothing_inherits_the_base_default() {
        let _home = isolated_home();
        let mut config = ProvidersConfig::default();
        config.upsert(
            "gw".to_string(),
            serde_json::from_str(r#"{"protocol":"openai"}"#).unwrap(),
        );
        config.save().unwrap();

        match resolve_tier("gw", ModelTier::Medium) {
            TierLookup::NoModelForTier(base) => assert_eq!(base.slug, openai_spec().slug),
            other => panic!("expected the base default, got {other:?}"),
        }
    }

    #[test]
    fn a_tiered_request_resolves_the_declared_model_not_the_base_default() {
        let _home = isolated_home();
        let mut config = ProvidersConfig::default();
        config.upsert("gw".to_string(), openai_def("local-only"));
        config.save().unwrap();

        let model = crate::model::Model::from_tier_dynamic("gw", ModelTier::Strong).unwrap();
        assert_eq!(model.id, "local-only");
        assert_eq!(model.spec(), "gw/local-only");
    }

    const LIKE_TARGET: &str = "zai/glm-5.3";
    const LIKE_SLUG: &str = "custom-gw";
    const LIKE_MODEL: &str = "local-v4";

    fn like_row(like: &str, fields: &str) -> ProviderDef {
        serde_json::from_str(&format!(
            r#"{{"protocol":"openai","models":[{{"id":"{LIKE_MODEL}","like":"{like}"{fields}}}]}}"#
        ))
        .unwrap()
    }

    #[test]
    fn like_lends_capabilities_but_not_limits_or_price() {
        let model = model_from_def(
            &like_row(LIKE_TARGET, ""),
            openai_spec(),
            LIKE_SLUG,
            LIKE_MODEL,
        );
        assert_eq!(model.family, ModelFamily::Glm);
        assert_eq!(model.vision_with_source(), (false, FactSource::Like));
        assert!(!model.supports_tool_examples());
        assert_eq!(model.sources.context_window, FactSource::Default);
        assert_eq!(model.context_window, openai_spec().fallback_context_window);
        assert_eq!(model.max_output_tokens, openai_spec().fallback_max_output);
        assert!(model.pricing.is_zero());
    }

    #[test]
    fn a_stated_field_wins_over_like() {
        let def = like_row(
            LIKE_TARGET,
            r#","supports_vision":true,"context_window":1024"#,
        );
        let model = model_from_def(&def, openai_spec(), LIKE_SLUG, LIKE_MODEL);
        assert_eq!(model.vision_with_source(), (true, FactSource::Config));
        assert_eq!(model.context_window, 1024);
        assert_eq!(model.sources.context_window, FactSource::Config);
    }

    #[test]
    fn an_unknown_like_is_ignored() {
        let def = like_row("nobody/nothing", "");
        let model = model_from_def(&def, openai_spec(), LIKE_SLUG, LIKE_MODEL);
        assert_eq!(model.family, openai_spec().family);
        assert_eq!(model.context_window, openai_spec().fallback_context_window);
    }

    // The exact regression this fixes: discovery parsed context_window but
    // never stored it, so custom models always got the protocol fallback.
    #[test]
    fn discovered_metadata_flows_into_custom_model_from_def() {
        let slug = "custom-discovery-metadata-test";
        let model_id = "vllm-model";
        let expected_window: u32 = 131_072;
        let expected_output: u32 = 8_192;

        crate::model_registry::set_known_models(
            slug,
            vec![ModelInfo {
                context_window: Some(expected_window),
                max_output_tokens: Some(expected_output),
                ..ModelInfo::id_only(model_id.to_string())
            }],
        );

        let def = openai_def(model_id);
        let model = model_from_def(&def, openai_spec(), slug, model_id);
        assert_eq!(model.context_window, expected_window);
        assert_eq!(model.max_output_tokens, Some(expected_output));
    }

    #[test_case(Some(true), Some(false), None, true ; "declared_outranks_discovery")]
    #[test_case(None, Some(false), None, false ; "text_only_discovery_turns_vision_off")]
    #[test_case(None, Some(true), None, true ; "image_discovery_keeps_vision_on")]
    #[test_case(None, Some(true), Some(LIKE_TARGET), true ; "image_discovery_outranks_like")]
    #[test_case(None, None, Some(LIKE_TARGET), false ; "like_fills_what_discovery_leaves_out")]
    fn discovered_vision_flows_into_custom_model(
        declared: Option<bool>,
        discovered: Option<bool>,
        like: Option<&str>,
        expected: bool,
    ) {
        let slug = format!("custom-vision-test-{declared:?}-{discovered:?}-{like:?}");
        let model_id = "vllm-model";
        crate::model_registry::set_known_models(
            &slug,
            vec![ModelInfo {
                supports_vision: discovered,
                ..ModelInfo::id_only(model_id.to_string())
            }],
        );
        let mut def = openai_def(model_id);
        def.models[0].supports_vision = declared;
        def.models[0].like = like.map(str::to_string);
        let model = model_from_def(&def, openai_spec(), &slug, model_id);
        assert_eq!(model.supports_vision(), expected);
    }

    const ENDPOINT_INPUT_PRICE: f64 = 0.5;
    const ENDPOINT_OUTPUT_PRICE: f64 = 1.5;
    const DECLARED_INPUT_PRICE: f64 = 3.0;
    const DECLARED_OUTPUT_PRICE: f64 = 15.0;

    fn seed_discovered_pricing(slug: &str, model_id: &str, pricing: ModelPricing) {
        crate::model_registry::set_known_models(
            slug,
            vec![ModelInfo {
                pricing: Some(pricing),
                ..ModelInfo::id_only(model_id.to_string())
            }],
        );
    }

    #[test]
    fn discovered_pricing_fills_a_model_with_no_declared_rates() {
        let slug = "custom-discovery-pricing-test";
        let model_id = "endpoint-priced";
        seed_discovered_pricing(
            slug,
            model_id,
            ModelPricing::per_million(ENDPOINT_INPUT_PRICE, ENDPOINT_OUTPUT_PRICE, 0.0, 0.0),
        );

        let model = model_from_def(&openai_def(model_id), openai_spec(), slug, model_id);
        assert_eq!(model.pricing.input, ENDPOINT_INPUT_PRICE);
        assert_eq!(model.pricing.output, ENDPOINT_OUTPUT_PRICE);
    }

    #[test]
    fn declared_pricing_wins_over_discovered_pricing() {
        let slug = "custom-declared-pricing-test";
        let model_id = "declared-price-wins";
        seed_discovered_pricing(
            slug,
            model_id,
            ModelPricing::per_million(ENDPOINT_INPUT_PRICE, ENDPOINT_OUTPUT_PRICE, 0.0, 0.0),
        );
        let mut def = openai_def(model_id);
        def.models[0].pricing_input = Some(DECLARED_INPUT_PRICE);
        def.models[0].pricing_output = Some(DECLARED_OUTPUT_PRICE);

        let model = model_from_def(&def, openai_spec(), slug, model_id);
        assert_eq!(model.pricing.input, DECLARED_INPUT_PRICE);
        assert_eq!(model.pricing.output, DECLARED_OUTPUT_PRICE);
    }

    #[test]
    fn discovered_zero_price_marks_the_model_free() {
        let slug = "custom-discovery-free-test";
        let model_id = "endpoint-free";
        seed_discovered_pricing(slug, model_id, ModelPricing::ZERO);

        let model = model_from_def(&openai_def(model_id), openai_spec(), slug, model_id);
        assert!(model.is_free());
    }

    #[test]
    fn overlay_declared_tiers_sets_tier_for_declared_models_only() {
        let def: ProviderDef = serde_json::from_str(
            r#"{"protocol":"openai","models":[{"id":"declared","tier":"strong"}]}"#,
        )
        .unwrap();
        let mut models = vec![
            ModelInfo::id_only("declared".to_string()),
            ModelInfo::id_only("undeclared".to_string()),
        ];

        overlay_declared_tiers(&def, &mut models);
        assert_eq!(models[0].tier, Some(ModelTier::Strong));
        assert_eq!(models[1].tier, None);
    }

    #[test_case(Some(PROBED_KEY), ProviderStatus::Live, &["probed-gw/declared", "probed-gw/listed"] ; "keyed_entry_probes_on_the_key_it_checked")]
    #[test_case(None, ProviderStatus::MissingKey, &[] ; "keyless_entry_reports_without_a_probe")]
    #[tokio::test]
    async fn discovery_probes_only_an_entry_with_a_key(
        api_key: Option<&str>,
        status: ProviderStatus,
        models: &[&str],
    ) {
        let _home = isolated_home();
        let (base_url, requests) = serve(PROBED_MODELS_PAGE);
        let def = serde_json::from_value(json!({
            "protocol": "openai",
            "base_url": base_url,
            "api_key": api_key,
            "discover_models": true,
            "models": [{"id": PROBED_DECLARED_MODEL}],
        }))
        .unwrap();
        let mut config = ProvidersConfig::default();
        config.upsert(PROBED_SLUG.into(), def);
        config.save().unwrap();

        let mut batches = Vec::new();
        discover_models(Timeouts::default(), |batch| {
            batches.push((batch.provider, batch.models, batch.status))
        })
        .await;

        let sent: Vec<String> = requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.authorization().to_owned())
            .collect();
        assert_eq!(sent, Vec::from_iter(api_key.map(bearer_value)));
        let expected = models.iter().map(|spec| spec.to_string()).collect();
        assert_eq!(batches, [(PROBED_SLUG.to_owned(), expected, status)]);
    }

    /// A custom `openai` entry is the one place a user can hand us a model
    /// with its own thinking words, so the declaration has to reach the body.
    /// A model that declares nothing keeps the v0.5.5 body: the disabled block
    /// when off, nothing when on. `supports_thinking = true` adds the effort.
    /// Declaring fields replaces both wholesale, so a mode left out sends
    /// nothing.
    #[test_case(r#"{"id":"m"}"#, ThinkingConfig::Off, json!({"model": "m", "thinking": {"type": "disabled"}}) ; "undeclared_off_sends_disabled")]
    #[test_case(r#"{"id":"m"}"#, ThinkingConfig::Effort(High), json!({"model": "m"}) ; "undeclared_effort_sends_nothing")]
    #[test_case(r#"{"id":"m"}"#, ThinkingConfig::Adaptive, json!({"model": "m"}) ; "undeclared_adaptive_sends_nothing")]
    #[test_case(r#"{"id":"m"}"#, ThinkingConfig::Budget(4096), json!({"model": "m"}) ; "undeclared_budget_sends_nothing")]
    #[test_case(PINNED_MODEL, ThinkingConfig::Off, json!({"model": "m", "thinking": {"type": "disabled"}}) ; "pinned_off_sends_disabled")]
    #[test_case(PINNED_MODEL, ThinkingConfig::Effort(Low), json!({"model": "m", "reasoning_effort": "low"}) ; "pinned_effort_is_sent")]
    #[test_case(PINNED_MODEL, ThinkingConfig::Effort(Minimal), json!({"model": "m", "reasoning_effort": "low"}) ; "pinned_minimal_rises_to_the_lowest_level")]
    #[test_case(PINNED_MODEL, ThinkingConfig::Effort(Max), json!({"model": "m", "reasoning_effort": "high"}) ; "pinned_max_drops_to_the_highest_level")]
    #[test_case(PINNED_MODEL, ThinkingConfig::Adaptive, json!({"model": "m"}) ; "pinned_adaptive_leaves_it_to_the_server")]
    #[test_case(r#"{"id":"m","supports_thinking":false}"#, ThinkingConfig::Effort(High), json!({"model": "m"}) ; "no_thinking_sends_nothing")]
    #[test_case(r#"{"id":"m","requires_thinking":true}"#, ThinkingConfig::Effort(High), json!({"model": "m", "reasoning_effort": "high"}) ; "required_thinking_sends_the_effort")]
    #[test_case(PINNED_FIELDS_MODEL, ThinkingConfig::Effort(High), json!({"model": "m", "reasoning_effort": "xhigh"}) ; "declared_fields_outrank_the_pin")]
    #[test_case(FIELDS_MODEL, ThinkingConfig::Effort(High), json!({"model": "m", "reasoning_effort": "xhigh"}) ; "declared_level_merges")]
    #[test_case(FIELDS_MODEL, ThinkingConfig::Off, json!({"model": "m"}) ; "declared_without_off_sends_nothing")]
    fn custom_openai_chat_thinking_body(
        model_json: &str,
        thinking: ThinkingConfig,
        expected: Value,
    ) {
        let def: ProviderDef = serde_json::from_str(&format!(
            r#"{{"protocol":"openai","models":[{model_json}]}}"#
        ))
        .unwrap();
        let model = model_from_def(&def, openai_spec(), "custom-gw", "m");
        let mut body = json!({"model": "m"});
        thinking.apply_thinking(&mut body, &model, ThinkingFallback::None);
        assert_eq!(body, expected);
    }

    /// Only the openai chat path merges the fragments, so carrying them
    /// anywhere else just hides them. Dropping them loudly is how the user
    /// finds out the keys did nothing.
    #[test_case("openai", true ; "chat_path_reads_them")]
    #[test_case("openai-responses", false ; "responses_path_has_no_thinking_wiring")]
    #[test_case("anthropic", false ; "anthropic_spells_thinking_its_own_way")]
    fn thinking_fields_reach_only_the_path_that_reads_them(protocol: &str, kept: bool) {
        let def: ProviderDef = serde_json::from_str(&format!(
            r#"{{"protocol":"{protocol}","models":[{FIELDS_MODEL}]}}"#
        ))
        .unwrap();
        let base = protocol_spec(def.protocol.unwrap());
        let model = model_from_def(&def, base, "custom-gw", "m");
        assert_eq!(model.thinking_fields.is_some(), kept);
    }

    const GATEWAY_SLUG: &str = "litellm";
    const GATEWAY_MODEL: &str = "gpt-5.6-terra";
    const PROMPT: &str = "hi";
    const LITELLM_REFUSAL: Canned = Canned::json(
        400,
        r#"{"error":{"message":"litellm.UnsupportedParamsError: azure does not support parameters: ['thinking'], for model=gpt-5.6-terra.","code":"400"}}"#,
    );
    const EFFORT_REFUSAL: Canned = Canned::json(
        400,
        r#"{"error":{"message":"unsupported parameter: reasoning_effort","type":"invalid_request_error"}}"#,
    );
    const XAI_REFUSAL: Canned = Canned::json(
        400,
        r#"{"code":"Client specified an invalid argument","error":"Model grok-4 does not support parameter reasoningEffort."}"#,
    );
    const STREAMED_REFUSAL: Canned = Canned::sse(
        "data: {\"error\":{\"message\":\"unsupported parameter: reasoning_effort\"}}\n\n",
    );
    const STREAMED_OVERLOAD: Canned = Canned::sse(
        "data: {\"error\":{\"code\":\"1305\",\"message\":\"kimi-k2-thinking is overloaded\"}}\n\n",
    );
    const BROKEN_STREAM: Canned = Canned::sse(
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: {\"error\":{\"message\":\"upstream broke\"}}\n\n",
    );
    const HIGH_REFUSAL: Canned = Canned::json(
        400,
        r#"{"error":{"message":"Unsupported value: 'high'","param":"reasoning_effort"}}"#,
    );
    const RESPONSES_HIGH_REFUSAL: Canned = Canned::json(
        400,
        r#"{"error":{"message":"Unsupported value: 'high'","param":"reasoning.effort"}}"#,
    );
    const UNRELATED_REFUSAL: Canned = Canned::json(
        400,
        r#"{"error":{"message":"messages.0: thinking is not allowed in a user turn"}}"#,
    );
    const UNAVAILABLE: Canned =
        Canned::json(503, r#"{"error":{"message":"upstream unavailable"}}"#);
    const ANSWER: Canned = Canned::sse(
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n",
    );

    struct Gateway {
        provider: Box<dyn Provider>,
        model: Model,
        requests: Requests,
    }

    impl Gateway {
        fn serve(thinking_fields: Value, script: &'static [Canned]) -> Self {
            Self::serve_model(
                json!({"id": GATEWAY_MODEL, "thinking_fields": thinking_fields}),
                script,
            )
        }

        fn serve_model(model: Value, script: &'static [Canned]) -> Self {
            let (base_url, requests) = serve(script);
            let def: ProviderDef = serde_json::from_value(json!({
                "protocol": "openai",
                "models": [model],
            }))
            .unwrap();
            let auth = ResolvedAuth::new(GATEWAY_SLUG, Vec::new())
                .unwrap()
                .with_base_url(Some(base_url));
            Self {
                provider: super::super::codec::build(
                    CodecOptions::new(Protocol::Openai, GATEWAY_SLUG),
                    Arc::new(Mutex::new(auth)),
                    Timeouts::default(),
                ),
                model: model_from_def(&def, openai_spec(), GATEWAY_SLUG, GATEWAY_MODEL),
                requests,
            }
        }

        async fn ask(&self) -> Result<StreamResponse, AgentError> {
            self.ask_with(ThinkingConfig::Off).await
        }

        async fn ask_with(&self, thinking: ThinkingConfig) -> Result<StreamResponse, AgentError> {
            let (tx, _rx) = unbounded_channel();
            self.provider
                .stream_message(
                    &self.model,
                    &[Message::user(PROMPT.to_owned())],
                    "",
                    &json!([]),
                    &tx,
                    RequestOptions {
                        thinking,
                        ..Default::default()
                    },
                    None,
                )
                .await
        }

        fn sent_thinking(&self) -> Vec<bool> {
            self.sent(THINKING_FIELD)
        }

        fn sent(&self, field: &str) -> Vec<bool> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|request| request.json().get(field).is_some())
                .collect()
        }
    }

    /// #1302. The last refusal fails the test if the block ever goes out again.
    #[tokio::test]
    async fn a_refused_default_thinking_block_is_dropped_and_remembered() {
        const SCRIPT: &[Canned] = &[LITELLM_REFUSAL, ANSWER, ANSWER, LITELLM_REFUSAL];
        let gateway = Gateway::serve(Value::Null, SCRIPT);

        assert!(gateway.ask().await.is_ok());
        assert!(gateway.ask().await.is_ok());
        assert_eq!(gateway.sent_thinking(), [true, false, false]);
    }

    #[test_case(&[LITELLM_REFUSAL, UNAVAILABLE, LITELLM_REFUSAL, ANSWER] ; "replay_unavailable")]
    #[test_case(&[UNRELATED_REFUSAL, UNRELATED_REFUSAL, LITELLM_REFUSAL, ANSWER] ; "refusal_that_only_mentions_thinking")]
    #[tokio::test]
    async fn a_failed_replay_is_not_remembered(script: &'static [Canned]) {
        let gateway = Gateway::serve(Value::Null, script);

        assert!(gateway.ask().await.is_err());
        assert!(gateway.ask().await.is_ok());
        assert_eq!(gateway.sent_thinking(), [true, false, true, false]);
    }

    /// `supports_thinking = true` was accepted and sent nothing before, so an
    /// entry that has it must keep working on a gateway that takes no effort.
    #[test_case(&[XAI_REFUSAL, ANSWER, ANSWER] ; "worded_its_own_way")]
    #[test_case(&[STREAMED_REFUSAL, ANSWER, ANSWER] ; "inside_the_stream")]
    #[tokio::test]
    async fn a_refused_pinned_effort_is_dropped_and_remembered(script: &'static [Canned]) {
        let gateway = Gateway::serve_model(
            json!({"id": GATEWAY_MODEL, "supports_thinking": true}),
            script,
        );

        assert!(gateway.ask_with(ThinkingConfig::Effort(Low)).await.is_ok());
        assert!(gateway.ask_with(ThinkingConfig::Effort(Low)).await.is_ok());
        assert_eq!(gateway.sent(EFFORT_FIELD), [true, false, false]);
    }

    /// The replay works because the overload passed, so the user's setting has to
    /// go out again.
    #[tokio::test]
    async fn an_unrelated_error_in_the_stream_is_not_remembered() {
        const SCRIPT: &[Canned] = &[STREAMED_OVERLOAD, ANSWER, ANSWER];
        let gateway = Gateway::serve(Value::Null, SCRIPT);

        assert!(gateway.ask().await.is_ok());
        assert!(gateway.ask().await.is_ok());
        assert_eq!(gateway.sent_thinking(), [true, false, true]);
    }

    /// The user already sees the first half, so a replay would show it twice.
    #[tokio::test]
    async fn a_stream_that_breaks_halfway_is_not_replayed() {
        const SCRIPT: &[Canned] = &[BROKEN_STREAM, ANSWER];
        let gateway = Gateway::serve(Value::Null, SCRIPT);

        assert!(gateway.ask().await.is_err());
        assert_eq!(gateway.sent_thinking(), [true]);
    }

    /// LiteLLM in front of Azure refuses the block and takes the effort, so one
    /// refusal must not cost the other field.
    #[test_case(LITELLM_REFUSAL, [ThinkingConfig::Off, ThinkingConfig::Effort(Low)], [THINKING_FIELD, EFFORT_FIELD] ; "block_refused_effort_still_sent")]
    #[test_case(EFFORT_REFUSAL, [ThinkingConfig::Effort(Low), ThinkingConfig::Off], [EFFORT_FIELD, THINKING_FIELD] ; "effort_refused_block_still_sent")]
    #[tokio::test]
    async fn a_refusal_is_remembered_for_its_field_only(
        refusal: Canned,
        [refused_mode, taken_mode]: [ThinkingConfig; 2],
        [refused, taken]: [&str; 2],
    ) {
        let script = Vec::leak(vec![refusal, ANSWER, ANSWER, ANSWER]);
        let gateway = Gateway::serve_model(
            json!({"id": GATEWAY_MODEL, "supports_thinking": true}),
            script,
        );

        for mode in [refused_mode, taken_mode, refused_mode] {
            assert!(gateway.ask_with(mode).await.is_ok());
        }
        assert_eq!(gateway.sent(refused), [true, false, false, false]);
        assert_eq!(gateway.sent(taken), [false, false, true, false]);
    }

    /// A refused `high` must not silently cost the user `low` as well.
    #[test_case(HIGH_REFUSAL ; "chat_spelling")]
    #[test_case(RESPONSES_HIGH_REFUSAL ; "responses_spelling")]
    #[tokio::test]
    async fn a_refused_level_leaves_the_others(refusal: Canned) {
        let script = Vec::leak(vec![refusal, ANSWER, ANSWER, ANSWER]);
        let gateway = Gateway::serve_model(
            json!({"id": GATEWAY_MODEL, "supports_thinking": true}),
            script,
        );

        for level in [High, Low, High] {
            assert!(
                gateway
                    .ask_with(ThinkingConfig::Effort(level))
                    .await
                    .is_ok()
            );
        }
        assert_eq!(gateway.sent(EFFORT_FIELD), [true, false, true, false]);
    }

    #[tokio::test]
    async fn a_declared_thinking_block_is_never_dropped() {
        const SCRIPT: &[Canned] = &[LITELLM_REFUSAL; 2];
        let gateway = Gateway::serve(json!({"off": {THINKING_FIELD: {"type": "off"}}}), SCRIPT);

        assert!(gateway.ask().await.is_err());
        assert_eq!(gateway.sent_thinking(), [true]);
    }

    use crate::TokenUsage;

    fn subsidised_def(protocol: &str, model_id: &str) -> ProviderDef {
        serde_json::from_str(&format!(
            r#"{{"protocol":"{protocol}","subsidised_by":"Max","models":[{{"id":"{model_id}"}}]}}"#
        ))
        .unwrap()
    }

    #[test]
    fn catalog_fallback_only_for_unpriced_subsidised_anthropic() {
        let zero = ModelPricing::ZERO;
        assert_eq!(
            catalog_fallback_id(anthropic_spec(), &zero, true, "claude-x"),
            Some("claude-x")
        );
        // `-1m` context variants price the same as their base model.
        assert_eq!(
            catalog_fallback_id(anthropic_spec(), &zero, true, "claude-x-1m"),
            Some("claude-x")
        );
        // Another protocol must never pick up Anthropic catalog rates.
        assert_eq!(
            catalog_fallback_id(openai_spec(), &zero, true, "claude-x"),
            None
        );
        // Declared/discovered rates win over the catalog.
        let priced = ModelPricing::per_million(3.0, 15.0, 0.0, 0.0);
        assert_eq!(
            catalog_fallback_id(anthropic_spec(), &priced, true, "claude-x"),
            None
        );
        // No subsidy, no reference price to backfill.
        assert_eq!(
            catalog_fallback_id(anthropic_spec(), &zero, false, "claude-x"),
            None
        );
    }

    // The subsidy is stamped whichever path supplied the rates, and an
    // unpriced non-Anthropic model must not report a false $0 bill.
    #[test]
    fn subsidised_def_stamps_declared_pricing() {
        let mut def = subsidised_def("openai", "my-model");
        def.models[0].pricing_input = Some(3.0);
        def.models[0].pricing_output = Some(15.0);
        let model = model_from_def(&def, openai_spec(), "my-proxy", "my-model");
        assert_eq!(model.subsidy_source(), Some("Max"));
        assert_eq!(model.pricing.input, 3.0);
        let usage = TokenUsage {
            input: 1_000_000,
            output: 0,
            cache_creation: 0,
            cache_read: 0,
            ..Default::default()
        };
        assert_eq!(model.billed_cost(&usage, false), Some(0.0));
    }

    #[test]
    fn subsidised_def_without_pricing_stays_unpriced() {
        let def = subsidised_def("openai", "my-model");
        let model = model_from_def(&def, openai_spec(), "my-proxy", "my-model");
        assert_eq!(model.subsidy_source(), Some("Max"));
        assert!(model.pricing.is_zero());
        let usage = TokenUsage {
            input: 1_000_000,
            output: 0,
            cache_creation: 0,
            cache_read: 0,
            ..Default::default()
        };
        assert_eq!(model.billed_cost(&usage, false), None);
    }
}
