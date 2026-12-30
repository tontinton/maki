use std::sync::Arc;

use maki_config::ModelPolicy;
use maki_protocol::ModelInfo;
use maki_providers::provider::{available_model_specs, fetch_all_models};
use maki_providers::spec::ProviderRegistry;
use tokio::sync::watch;

/// What the user of this machine calls the provider `slug`, if not by the slug. A client
/// elsewhere cannot look it up.
pub(crate) fn provider_name(slug: &str) -> Option<String> {
    Some(ProviderRegistry::display_name_or_slug(slug)).filter(|name| name != slug)
}

fn named(spec: String) -> ModelInfo {
    ModelInfo {
        provider_name: spec
            .split_once('/')
            .and_then(|(slug, _)| provider_name(slug)),
        spec,
    }
}

/// The models a session can switch to.
#[derive(Debug, Default)]
pub struct ModelCatalog {
    models: Vec<ModelInfo>,
}

impl ModelCatalog {
    pub fn new(specs: Vec<String>) -> Self {
        Self {
            models: specs.into_iter().map(named).collect(),
        }
    }

    pub fn models(&self) -> &[ModelInfo] {
        &self.models
    }

    /// Discovery lands in batches after a frontend built its selector from
    /// the offline list, so a batch adds to the list rather than replacing
    /// it. `true` when it added something worth announcing.
    pub fn merge(&mut self, batch: Vec<String>) -> bool {
        let known = self.models.len();
        for spec in batch {
            if self.models.iter().all(|model| model.spec != spec) {
                self.models.push(named(spec));
            }
        }
        self.models.len() != known
    }
}

/// Starts with what the static manifests know. They miss providers that only
/// list their models over the wire (OpenRouter and friends), so the same
/// discovery the TUI runs happens here, in the background. Each batch lands the
/// moment it is there: the slowest source is a cold catalog download, and a
/// provider the user could already pick from should not wait behind it.
pub fn discover(policy: Arc<ModelPolicy>) -> watch::Receiver<ModelCatalog> {
    let offline = ModelCatalog::new(available_model_specs(&policy));
    let (catalog, known) = watch::channel(offline);
    tokio::spawn(async move {
        fetch_all_models(&policy, |batch| {
            catalog.send_if_modified(|catalog| catalog.merge(batch.models));
        })
        .await;
    });
    known
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use maki_config::providers::{ProviderDef, ProvidersConfig};
    use maki_providers::test_support::isolated_home;

    use super::*;

    const NAMED: &str = "work-gateway";
    const NAME: &str = "Work Gateway";
    const UNNAMED: &str = "spare-gateway";

    /// Whether it is in the first list or comes with a later batch.
    #[test]
    fn a_model_brings_the_name_of_its_provider() {
        let _home = isolated_home();
        let named = ProviderDef {
            display_name: Some(NAME.into()),
            ..ProviderDef::default()
        };
        let providers = [(NAMED, named), (UNNAMED, ProviderDef::default())];
        let config = ProvidersConfig {
            providers: HashMap::from(providers.map(|(slug, def)| (slug.to_owned(), def))),
        };
        config.save().unwrap();

        let [first, later] = ["a", "b"].map(|model| format!("{NAMED}/{model}"));
        let unnamed = format!("{UNNAMED}/a");
        let mut catalog = ModelCatalog::new(vec![first.clone()]);
        assert!(catalog.merge(vec![first.clone(), later.clone(), unnamed.clone()]));

        let info = |spec, name: Option<&str>| ModelInfo {
            spec,
            provider_name: name.map(str::to_owned),
        };
        let expected = [
            info(first, Some(NAME)),
            info(later, Some(NAME)),
            info(unnamed, None),
        ];
        assert_eq!(catalog.models(), expected);
    }
}
