//! On-disk cache of discovered model specs, so the model picker shows the last
//! discovery instantly instead of waiting on every provider's /models
//! endpoint. Live discovery always runs right after, and each provider's live
//! answer replaces what the cache said about it.
//!
//! The cache only ever feeds the picker list. It never touches the model
//! registry, so pricing, context windows, tier picks and
//! [`crate::model_registry::discovery_complete`] only ever see this run's
//! probe.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use maki_config::ModelPolicy;
use maki_storage::{StateDir, blocking};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{debug, warn};

use crate::provider::{ModelBatch, ProviderStatus, build_registry, fetch_built, provider_of};
use crate::providers::custom;
use crate::spec::{Owner, ProviderRegistry};

const CACHE_FILE: &str = "discovered-models.json";

/// Credential changes are caught by the fingerprint, so the age bound only has
/// to stop a long-abandoned file from seeding a picker with models a provider
/// has since retired. Live discovery corrects the list seconds later either
/// way, which is why this is generous rather than tight.
const MAX_AGE_MS: u64 = 7 * 24 * 60 * 60 * 1000;

const PLUGIN_LOGIN: &str = "plugin login";

#[derive(Serialize, Deserialize, Default)]
struct ModelsCache {
    /// Digest of the credentials this list was discovered under, from
    /// [`fingerprint`]. One cache file serves every maki process on the
    /// machine, so without it a shell logged into account A replays its list
    /// into a shell logged into account B and the picker offers models that
    /// account cannot touch.
    fingerprint: String,
    /// Unix milliseconds, for [`MAX_AGE_MS`].
    written_at: u64,
    specs: Vec<String>,
}

/// What the model picker should show right now.
pub struct ModelList {
    pub specs: Vec<String>,
    /// What each provider that answered this run said. A recent missing from
    /// `specs` is retired only if its provider is [`ProviderStatus::Live`];
    /// any other may simply have failed its probe.
    pub providers: HashMap<String, ProviderStatus>,
    /// Some provider has not answered yet, so the list may still grow.
    pub loading: bool,
}

/// One discovery run as the picker sees it: last run's specs, with each
/// provider's share swapped for its live answer as that lands.
#[derive(Default)]
struct Listing {
    replayed: Vec<String>,
    live: Vec<String>,
    providers: HashMap<String, ProviderStatus>,
    /// A provider that cannot be reached warns and falls back to its static
    /// specs, so warnings are how discovery reports a failed probe. Without
    /// this, an empty run reads as "offline" even when the real cause is an
    /// expired token or a revoked key.
    degraded: bool,
}

impl Listing {
    /// Replaces rather than merges, so a model the provider dropped since
    /// last run leaves the picker instead of failing when picked.
    fn add_live(&mut self, batch: &ModelBatch) {
        self.degraded |= matches!(batch.status, ProviderStatus::Failed(_));
        self.replayed
            .retain(|old| provider_of(old) != batch.provider);
        for spec in &batch.models {
            if !self.live.contains(spec) {
                self.live.push(spec.clone());
            }
        }
        self.providers
            .insert(batch.provider.clone(), batch.status.clone());
    }

    fn snapshot(&self) -> ModelList {
        ModelList {
            specs: self.live.iter().chain(&self.replayed).cloned().collect(),
            providers: self.providers.clone(),
            loading: true,
        }
    }

    /// Whatever is still replayed belongs to a provider that never answered
    /// this run (logged out, removed from config), so it goes too.
    fn finish(mut self) -> ModelList {
        self.replayed.clear();
        ModelList {
            specs: self.live,
            providers: self.providers,
            loading: false,
        }
    }
}

fn cache_path() -> Option<PathBuf> {
    maki_storage::paths::cache_dir()
        .ok()
        .map(|d| d.join(CACHE_FILE))
}

/// Providers whose credentials resolve right now, sorted: the registry ones
/// that `built` names, plus the ones `providers.toml` declares.
///
/// Catalog-backed slugs are deliberately absent: they are available only once
/// the models.dev catalog has warmed, so folding them in would change the
/// fingerprint between a cold start and the write at the end of discovery, and
/// the cache would miss every time.
fn resolved_providers<'a>(built: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut slugs: Vec<String> = built.into_iter().map(str::to_string).collect();
    slugs.extend(custom::declared_slugs());
    slugs.sort();
    slugs.dedup();
    slugs
}

/// A stable per-account identifier for `slug`, or `None` when the provider
/// offers nothing stable to key on.
///
/// The value never reaches disk: [`fingerprint`] only ever feeds it to a
/// digest. OAuth logins carry an `account_id`, which is exactly the
/// non-secret identifier wanted here. A key-based provider has nothing else
/// that tells one account from another, so as a last resort the key itself is
/// hashed in - it is sensitive, which is why it is hashed and never stored,
/// and it is also what has to change for a key downgraded between runs to
/// invalidate the cache. Access and refresh tokens are skipped on purpose:
/// they rotate, and a fingerprint that changed on every token refresh would
/// never hit.
fn account_identity(dir: &StateDir, slug: &str) -> Option<String> {
    if let Some(id) = maki_storage::auth::load_tokens(dir, slug).and_then(|t| t.account_id) {
        return Some(id);
    }
    if let Some(creds) = maki_storage::auth::load_provider_credentials(dir, slug) {
        return Some(creds.api_key);
    }
    // A plugin keeps whatever it likes from its own login, so all there is to
    // read is that somebody logged in.
    if maki_storage::auth::load_plugin_auth(dir, slug).is_some() {
        return Some(PLUGIN_LOGIN.to_string());
    }
    let env = ProviderRegistry::get(slug)?.api_key_env;
    std::env::var(env).ok().filter(|key| !key.is_empty())
}

fn digest(entries: &[(String, Option<String>)]) -> String {
    let mut hasher = Sha256::new();
    for (slug, identity) in entries {
        // Length-prefixed so ("ab", "c") and ("a", "bc") cannot collide.
        for part in [Some(slug.as_str()), identity.as_deref()] {
            let part = part.unwrap_or_default();
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part.as_bytes());
        }
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Identifies the credentials a discovery was taken under, so a cache written
/// by another account or by a since-downgraded key is treated as missing.
fn fingerprint<'a>(built: impl IntoIterator<Item = &'a str>) -> String {
    let dir = StateDir::resolve().ok();
    let entries: Vec<(String, Option<String>)> = resolved_providers(built)
        .into_iter()
        .map(|slug| {
            let identity = dir.as_ref().and_then(|d| account_identity(d, &slug));
            (slug, identity)
        })
        // OpenCode builds without a key while the catalog is cold and may not
        // once it is warm, so only a key says that somebody logged in.
        .filter(|(slug, identity)| identity.is_some() || !matches!(Owner::of(slug), Owner::Catalog))
        .collect();
    digest(&entries)
}

/// The [`fingerprint`] right now. It changes with a login, so a process that
/// outlives one can tell that its last discovery missed something.
pub async fn current_fingerprint() -> String {
    blocking(|| fingerprint(build_registry().iter().map(|(spec, _)| spec.slug))).await
}

async fn load_from(path: &Path) -> Option<ModelsCache> {
    let bytes = tokio::fs::read(path).await.ok()?;
    // A cache that fails to parse (corrupt, or written by an incompatible
    // version) is treated as absent: live discovery rewrites it.
    serde_json::from_slice(&bytes).ok()
}

fn store_at(path: &Path, cache: &ModelsCache) {
    match serde_json::to_vec(cache) {
        Ok(bytes) => {
            if let Err(e) = maki_storage::atomic_write(path, &bytes) {
                warn!(error = %e, "failed to write discovered-models cache");
            }
        }
        Err(e) => warn!(error = %e, "failed to serialize discovered-models cache"),
    }
}

/// Last run's specs when this run's credentials wrote them and they are not
/// past [`MAX_AGE_MS`], empty otherwise. A miss is not an error: live
/// discovery rewrites the file moments later regardless.
async fn replay(path: &Path, policy: &ModelPolicy, fingerprint: &str, now_ms: u64) -> Vec<String> {
    let Some(cache) = load_from(path).await else {
        return Vec::new();
    };
    if cache.fingerprint != fingerprint {
        debug!("discovered-models cache belongs to other credentials; ignoring");
        return Vec::new();
    }
    if now_ms.saturating_sub(cache.written_at) > MAX_AGE_MS {
        debug!("discovered-models cache is past its maximum age; ignoring");
        return Vec::new();
    }
    // The policy is applied on replay, not trusted from the cache file:
    // exclusions can change between runs.
    let mut specs = cache.specs;
    specs.retain(|spec| policy.allows(spec));
    specs
}

/// Rewrite the cache at `path` from a completed live discovery.
///
/// An empty result is worth recording when discovery itself worked: nothing is
/// configured or authenticated any more, and saying so is what stops
/// yesterday's list replaying at every start after a logout or a revoked key.
/// An empty result from a degraded run is a failed probe, so an existing good
/// cache survives it for the next start.
async fn store_discovery(path: PathBuf, listing: &Listing, fingerprint: String, now_ms: u64) {
    if listing.live.is_empty() && listing.degraded {
        return;
    }
    let cache = ModelsCache {
        fingerprint,
        written_at: now_ms,
        specs: listing.live.clone(),
    };
    blocking(move || store_at(&path, &cache)).await;
}

/// Like [`fetch_all_models`](crate::provider::fetch_all_models), but the
/// first `on_update` comes straight from the on-disk cache. Every call carries
/// the whole list to show, not a delta, plus the warning of the batch that
/// changed it. The last call has `loading` off and holds only this run's live
/// answer.
pub async fn fetch_all_models_cached(
    policy: &ModelPolicy,
    mut on_update: impl FnMut(ModelList, Option<String>),
) {
    let path = cache_path();
    let (built, fingerprint) = blocking(|| {
        let built = build_registry();
        let fingerprint = fingerprint(built.iter().map(|(spec, _)| spec.slug));
        (built, fingerprint)
    })
    .await;
    let replayed = match &path {
        Some(path) => replay(path, policy, &fingerprint, maki_storage::auth::now_millis()).await,
        None => Vec::new(),
    };
    let mut listing = Listing {
        replayed,
        ..Listing::default()
    };
    on_update(listing.snapshot(), None);

    fetch_built(built, policy, |batch| {
        listing.add_live(&batch);
        let warning = match batch.status {
            ProviderStatus::Failed(warning) => Some(warning),
            ProviderStatus::Live | ProviderStatus::MissingKey => None,
        };
        on_update(listing.snapshot(), warning);
    })
    .await;

    if let Some(path) = path {
        store_discovery(
            path,
            &listing,
            fingerprint,
            maki_storage::auth::now_millis(),
        )
        .await;
    }
    on_update(listing.finish(), None);
}

#[cfg(test)]
mod tests {
    use maki_config::providers::ProvidersConfig;
    use maki_storage::auth::{
        PluginAuthData, ProviderCredentials, save_plugin_auth, save_provider_credentials,
    };
    use test_case::test_case;

    use super::*;
    use crate::test_support::isolated_home;

    const FINGERPRINT: &str = "fingerprint-a";
    const NOW: u64 = 1_700_000_000_000;
    const DECLARED_SLUG: &str = "declared";
    const DECLARED_DEF: &str = r#"{"protocol":"openai","discover_models":true}"#;
    const HOOKED_SLUG: &str = "hooked";
    const KEYLESS_CATALOG_SLUG: &str = "opencode-go";
    const ZAI_KEY: (&str, &str) = ("zai", "zai-key");
    const OPENAI_KEY: (&str, &str) = ("openai", "openai-key");

    fn specs(specs: &[&str]) -> Vec<String> {
        specs.iter().map(|s| s.to_string()).collect()
    }

    fn cache_of(cached: &[&str]) -> ModelsCache {
        ModelsCache {
            fingerprint: FINGERPRINT.to_string(),
            written_at: NOW,
            specs: specs(cached),
        }
    }

    fn cache_file(cached: &[&str]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILE);
        store_at(&path, &cache_of(cached));
        (dir, path)
    }

    fn batch(provider: &str, models: &[&str], status: ProviderStatus) -> ModelBatch {
        ModelBatch {
            provider: provider.to_string(),
            models: specs(models),
            status,
        }
    }

    fn listing(live: &[&str], degraded: bool) -> Listing {
        Listing {
            live: specs(live),
            degraded,
            ..Listing::default()
        }
    }

    #[tokio::test]
    async fn replay_applies_current_policy() {
        let (_dir, path) = cache_file(&["kept/model-a", "banned/model-b", "kept/model-c"]);
        let policy = ModelPolicy::new(&[], &["banned/*".to_string()]).unwrap();
        assert_eq!(
            replay(&path, &policy, FINGERPRINT, NOW).await,
            ["kept/model-a", "kept/model-c"]
        );
    }

    #[test_case("fingerprint-b", NOW                  ; "foreign_fingerprint")]
    #[test_case(FINGERPRINT,     NOW + MAX_AGE_MS + 1 ; "past_max_age")]
    #[tokio::test]
    async fn replay_misses(fingerprint: &str, now_ms: u64) {
        let (_dir, path) = cache_file(&["old/model"]);
        let policy = ModelPolicy::default();
        assert_eq!(
            replay(&path, &policy, FINGERPRINT, NOW + MAX_AGE_MS).await,
            ["old/model"]
        );
        assert!(replay(&path, &policy, fingerprint, now_ms).await.is_empty());
    }

    #[test]
    fn live_answer_replaces_that_providers_cached_specs() {
        let mut listing = Listing {
            replayed: specs(&["a/removed", "a/kept", "b/cached"]),
            ..Listing::default()
        };
        listing.add_live(&batch("a", &["a/kept", "a/new"], ProviderStatus::Live));
        let shown = listing.snapshot();
        assert!(shown.loading);
        assert_eq!(shown.specs, ["a/kept", "a/new", "b/cached"]);

        let done = listing.finish();
        assert!(!done.loading);
        assert_eq!(
            done.specs,
            ["a/kept", "a/new"],
            "a provider that never answered live must not keep its cached specs"
        );
        assert_eq!(
            done.providers,
            HashMap::from([("a".to_string(), ProviderStatus::Live)])
        );
    }

    /// A keyless provider answers with no models, and that still clears what
    /// the cache said about it.
    #[test]
    fn a_missing_key_clears_that_providers_cached_specs() {
        let mut listing = Listing {
            replayed: specs(&["a/cached", "b/cached"]),
            ..Listing::default()
        };
        listing.add_live(&batch("a", &[], ProviderStatus::MissingKey));
        let shown = listing.snapshot();
        assert_eq!(shown.specs, ["b/cached"]);
        assert_eq!(shown.providers["a"], ProviderStatus::MissingKey);
    }

    #[test_case(&[],            true,  &["good/model"] ; "degraded_empty_keeps_cache")]
    #[test_case(&[],            false, &[]             ; "authenticated_empty_is_recorded")]
    #[test_case(&["new/model"], false, &["new/model"]  ; "non_empty_rewrites_cache")]
    #[tokio::test]
    async fn store_discovery_cases(live: &[&str], degraded: bool, expected: &[&str]) {
        let (_dir, path) = cache_file(&["good/model"]);
        store_discovery(
            path.clone(),
            &listing(live, degraded),
            FINGERPRINT.to_string(),
            NOW,
        )
        .await;
        let cache = load_from(&path).await.unwrap();
        assert_eq!(cache.specs, expected);
        assert_eq!(cache.fingerprint, FINGERPRINT);
    }

    #[test]
    fn fingerprint_digests_built_and_declared_slugs_sorted() {
        let _home = isolated_home();
        let dir = StateDir::resolve().unwrap();
        for (slug, api_key) in [ZAI_KEY, OPENAI_KEY] {
            let creds = ProviderCredentials {
                api_key: api_key.to_string(),
                host: None,
            };
            save_provider_credentials(&dir, slug, &creds).unwrap();
        }
        save_plugin_auth(&dir, HOOKED_SLUG, &PluginAuthData::new()).unwrap();
        let mut config = ProvidersConfig::default();
        config.upsert(
            DECLARED_SLUG.to_string(),
            serde_json::from_str(DECLARED_DEF).unwrap(),
        );
        config.save().unwrap();

        let identified = |(slug, key): (&str, &str)| (slug.to_string(), Some(key.to_string()));
        assert_eq!(
            fingerprint([ZAI_KEY.0, HOOKED_SLUG, KEYLESS_CATALOG_SLUG, OPENAI_KEY.0]),
            digest(&[
                (DECLARED_SLUG.to_string(), None),
                identified((HOOKED_SLUG, PLUGIN_LOGIN)),
                identified(OPENAI_KEY),
                identified(ZAI_KEY),
            ])
        );
    }

    #[test]
    fn digest_separates_accounts_and_is_stable() {
        let a = vec![("openai".to_string(), Some("account-a".to_string()))];
        let b = vec![("openai".to_string(), Some("account-b".to_string()))];
        assert_eq!(digest(&a), digest(&a));
        assert_ne!(digest(&a), digest(&b));
        assert_ne!(digest(&a), digest(&[("openai".to_string(), None)]));
        assert!(
            !digest(&a).contains("account-a"),
            "an identifier must not be recoverable from the file"
        );
    }

    #[tokio::test]
    async fn corrupt_cache_loads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILE);
        std::fs::write(&path, b"{ not json").unwrap();
        assert!(load_from(&path).await.is_none());
        assert!(load_from(&dir.path().join("missing.json")).await.is_none());
        assert!(
            replay(&path, &ModelPolicy::default(), FINGERPRINT, NOW)
                .await
                .is_empty()
        );
    }
}
