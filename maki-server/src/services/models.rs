use std::sync::Arc;

use maki_config::ModelPolicy;
use maki_protocol::ModelInfo;
use maki_providers::Model;
use maki_providers::provider::{available_model_specs, fetch_all_models};
use maki_providers::spec::ProviderRegistry;
use tokio::sync::watch;

/// What the user of this machine calls the provider `slug`, if not by the slug. A client
/// elsewhere cannot look it up.
pub(crate) fn provider_name(slug: &str) -> Option<String> {
    Some(ProviderRegistry::display_name_or_slug(slug)).filter(|name| name != slug)
}

fn told(spec: String) -> ModelInfo {
    let info = ModelInfo {
        provider_name: spec
            .split_once('/')
            .and_then(|(slug, _)| provider_name(slug)),
        spec,
        ..ModelInfo::default()
    };
    let Ok(model) = Model::from_spec(&info.spec) else {
        return info;
    };
    let levels = model.thinking_options().into_iter();
    ModelInfo {
        context_window: Some(model.context_window),
        levels: Some(levels.map(|level| level.name.to_owned()).collect()),
        fast: (!model.fast_pending()).then(|| model.supports_fast()),
        images: Some(model.supports_vision()),
        ..info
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
            models: specs.into_iter().map(told).collect(),
        }
    }

    pub fn models(&self) -> &[ModelInfo] {
        &self.models
    }

    /// Discovery lands in batches after a frontend built its selector from
    /// the offline list, so a batch adds to the list rather than replacing
    /// it. By then more is known of a model that was in there. `true` when it
    /// changed something worth announcing.
    pub fn merge(&mut self, batch: Vec<String>) -> bool {
        let mut is_news = false;
        for info in batch.into_iter().map(told) {
            match self.models.iter_mut().find(|model| model.spec == info.spec) {
                Some(known) if *known == info => continue,
                Some(known) => *known = info,
                None => self.models.push(info),
            }
            is_news = true;
        }
        is_news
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
    use test_case::test_case;

    use super::*;

    const NAMED: &str = "work-gateway";
    const NAME: &str = "Work Gateway";
    const UNNAMED: &str = "spare-gateway";
    const THINKS: &str = "anthropic/claude-sonnet-4-6";
    const PLAIN: &str = "ollama/qwen3";
    const ONE_MODEL: &str = "one model is told once";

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

        let names = catalog.models().iter();
        let names: Vec<_> = names
            .map(|model| (&model.spec, model.provider_name.as_deref()))
            .collect();
        let expected = [(&first, Some(NAME)), (&later, Some(NAME)), (&unnamed, None)];
        assert_eq!(names, expected);
    }

    /// A client elsewhere offers the settings of a model by this alone.
    #[test_case(THINKS, true ; "a_model_that_thinks")]
    #[test_case(PLAIN, false ; "a_model_that_does_not")]
    fn a_model_brings_what_a_client_offers(spec: &str, thinks: bool) {
        let _home = isolated_home();
        let mut catalog = ModelCatalog::new(vec![spec.to_owned()]);
        let model = Model::from_spec(spec).unwrap();
        let [told] = catalog.models() else {
            panic!("{ONE_MODEL}");
        };
        assert_eq!(told.context_window, Some(model.context_window));
        assert_eq!(told.images, Some(model.supports_vision()));
        assert_eq!(told.fast, Some(model.supports_fast()));
        assert_eq!(told.levels.as_ref().map(Vec::is_empty), Some(!thinks));
        assert!(!catalog.merge(vec![spec.to_owned()]), "{ONE_MODEL}");
    }
}
