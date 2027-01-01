use std::collections::HashSet;
use std::sync::Arc;

use maki_config::ModelPolicy;
use maki_protocol::{ModelInfo, ModelList, ModelProvider, ProviderState};
use maki_providers::Model;
use maki_providers::models_cache::{ModelList as Found, fetch_all_models_cached};
use maki_providers::provider::{ProviderStatus, available_model_specs};
use maki_providers::spec::ProviderRegistry;
use tokio::sync::{Notify, watch};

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

fn slug_of(spec: &str) -> &str {
    spec.split_once('/').map_or(spec, |(slug, _)| slug)
}

/// Takes in what a look for models `found` so far. `false` if `known` has it all.
fn take(known: &mut ModelList, found: Found) -> bool {
    let answered = found.providers.into_iter();
    let mut providers: Vec<ModelProvider> = answered
        .map(|(provider, status)| ModelProvider {
            provider_name: provider_name(&provider),
            provider,
            state: match status {
                ProviderStatus::Live => ProviderState::Live,
                ProviderStatus::MissingKey => ProviderState::NoKey,
                ProviderStatus::Failed(reason) => ProviderState::Offline { reason },
            },
        })
        .collect();
    let mut specs = found.specs;
    if found.loading {
        // A client may be picking, so nothing goes before its provider answered.
        let answered: HashSet<&str> = providers.iter().map(|it| &*it.provider).collect();
        let silent = known.providers.iter();
        let silent = silent.filter(|it| !answered.contains(&*it.provider));
        let silent: Vec<ModelProvider> = silent.cloned().collect();
        let listed = specs.iter().map(|spec| slug_of(spec));
        let listed: HashSet<&str> = listed.chain(answered).collect();
        let kept = known.models.iter().map(|model| &model.spec);
        let kept = kept.filter(|spec| !listed.contains(slug_of(spec)));
        let kept: Vec<String> = kept.cloned().collect();
        specs.extend(kept);
        providers.extend(silent);
    }
    providers.sort_unstable_by(|a, b| a.provider.cmp(&b.provider));
    let list = ModelList {
        models: specs.into_iter().map(told).collect(),
        providers,
        is_loading: found.loading,
    };
    let is_news = list != *known;
    *known = list;
    is_news
}

/// The models the sessions of a host tell of. The default has none for good, since finding
/// them takes requests.
#[derive(Clone)]
pub struct Models {
    pub(crate) known: watch::Receiver<ModelList>,
    pub(crate) asked: Arc<Notify>,
}

impl Models {
    pub fn new(known: watch::Receiver<ModelList>) -> Self {
        Self {
            known,
            asked: Arc::default(),
        }
    }

    /// Starts with what the static manifests know. They miss providers that only list their
    /// models over the wire (OpenRouter and friends), so those are asked in the background.
    pub fn discover(policy: Arc<ModelPolicy>) -> Self {
        let offline = available_model_specs(&policy);
        Self::discover_from(offline, policy)
    }

    /// Starts with none, as the manifests take reading and a frontend wants its first frame.
    pub fn discover_later(policy: Arc<ModelPolicy>) -> Self {
        Self::discover_from(Vec::new(), policy)
    }

    /// Looks for as long as anybody has the list.
    fn discover_from(offline: Vec<String>, policy: Arc<ModelPolicy>) -> Self {
        let (list, known) = watch::channel(ModelList {
            models: offline.into_iter().map(told).collect(),
            is_loading: true,
            ..ModelList::default()
        });
        let models = Self::new(known);
        let asked = Arc::clone(&models.asked);
        tokio::spawn(async move {
            tokio::select! {
                () = keep_looking(&policy, &list, &asked) => {}
                () = list.closed() => {}
            }
        });
        models
    }

    /// Asks every provider again, like after a login.
    pub fn look_again(&self) {
        self.asked.notify_one();
    }
}

impl Default for Models {
    fn default() -> Self {
        Self::new(watch::channel(ModelList::default()).1)
    }
}

/// What each provider says is told the moment it is there: the slowest source is a cold
/// catalog download, and one the user could already pick from should not wait behind it.
/// Asked in the middle of a look it starts over, since a login may be new.
async fn keep_looking(policy: &ModelPolicy, list: &watch::Sender<ModelList>, asked: &Notify) {
    loop {
        let look = fetch_all_models_cached(policy, |found, _| {
            list.send_if_modified(|known| take(known, found));
        });
        tokio::select! {
            () = look => asked.notified().await,
            () = asked.notified() => {}
        }
    }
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
    const REASON: &str = "connection refused";
    const ONE_MODEL: &str = "one model is told once";

    fn found(specs: &[&str], providers: &[(&str, ProviderStatus)], loading: bool) -> Found {
        let providers = providers.iter().cloned();
        Found {
            specs: specs.iter().map(|spec| (*spec).to_owned()).collect(),
            providers: providers
                .map(|(slug, status)| (slug.to_owned(), status))
                .collect(),
            loading,
        }
    }

    fn specs(list: &ModelList) -> Vec<&str> {
        list.models.iter().map(|model| &*model.spec).collect()
    }

    /// Also of one that has no model to bring it.
    #[test]
    fn a_provider_goes_by_the_name_the_user_gave_it() {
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

        let models = [NAMED, UNNAMED].map(|slug| format!("{slug}/a"));
        let models = models.each_ref().map(String::as_str);
        let said = [
            (NAMED, ProviderStatus::MissingKey),
            (UNNAMED, ProviderStatus::MissingKey),
        ];
        let mut list = ModelList::default();
        assert!(take(&mut list, found(&models, &said, false)));

        let names = list.models.iter().map(|it| it.provider_name.as_deref());
        assert_eq!(names.collect::<Vec<_>>(), [Some(NAME), None]);
        let names = list.providers.iter();
        let names = names.map(|it| (&*it.provider, it.provider_name.as_deref()));
        assert_eq!(
            names.collect::<Vec<_>>(),
            [(UNNAMED, None), (NAMED, Some(NAME))]
        );
    }

    #[test_case(ProviderStatus::Live, ProviderState::Live ; "live")]
    #[test_case(ProviderStatus::MissingKey, ProviderState::NoKey ; "without_a_key")]
    #[test_case(ProviderStatus::Failed(REASON.into()), ProviderState::Offline { reason: REASON.into() } ; "offline")]
    fn a_list_says_how_each_provider_answered(status: ProviderStatus, state: ProviderState) {
        let _home = isolated_home();
        let mut list = ModelList::default();

        assert!(take(
            &mut list,
            found(&[], &[(UNNAMED, status.clone())], true)
        ));
        assert!(list.is_loading);
        assert_eq!(list.providers[0].state, state);

        let again = || found(&[], &[(UNNAMED, status.clone())], false);
        assert!(take(&mut list, again()));
        assert!(!list.is_loading);
        assert!(!take(&mut list, again()));
    }

    /// A user picks from it while the host asks again.
    #[test]
    fn what_a_provider_said_stands_until_it_answers_again() {
        let _home = isolated_home();
        let live = |slug| (slug, ProviderStatus::Live);
        let (kept, gone) = ("work-gateway/kept", "work-gateway/gone");
        let other = "spare-gateway/a";
        let mut list = ModelList::default();
        let first = found(&[kept, gone, other], &[live(NAMED), live(UNNAMED)], false);
        take(&mut list, first);

        take(&mut list, found(&[], &[], true));
        assert_eq!(specs(&list), [kept, gone, other]);
        assert_eq!(list.providers.len(), 2);

        take(&mut list, found(&[kept], &[live(NAMED)], true));
        assert_eq!(specs(&list), [kept, other]);
        assert_eq!(list.providers.len(), 2);

        take(&mut list, found(&[kept], &[live(NAMED)], false));
        assert_eq!(specs(&list), [kept]);
        assert_eq!(list.providers.len(), 1);
    }

    /// A client elsewhere offers the settings of a model by this alone.
    #[test_case(THINKS, true ; "a_model_that_thinks")]
    #[test_case(PLAIN, false ; "a_model_that_does_not")]
    fn a_model_brings_what_a_client_offers(spec: &str, thinks: bool) {
        let _home = isolated_home();
        let mut list = ModelList::default();
        take(&mut list, found(&[spec], &[], true));
        let model = Model::from_spec(spec).unwrap();
        let [told] = &list.models[..] else {
            panic!("{ONE_MODEL}");
        };
        assert_eq!(told.context_window, Some(model.context_window));
        assert_eq!(told.images, Some(model.supports_vision()));
        assert_eq!(told.fast, Some(model.supports_fast()));
        assert_eq!(told.levels.as_ref().map(Vec::is_empty), Some(!thinks));
        assert!(!take(&mut list, found(&[spec], &[], true)), "{ONE_MODEL}");
    }
}
