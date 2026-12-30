//! What is left of the user's quota at the providers a session used. A read asks
//! them all at once, apart from the session, so a provider that hangs holds up
//! neither the session nor the answers of the others.

use std::future::{Future, pending};
use std::mem;
use std::sync::Arc;
use std::time::Duration;

use maki_agent::{AgentSeed, ModelSlot};
use maki_protocol::{ModelSpend, ProviderQuota, QuotaLimit, QuotaState, SubscriptionId};
use maki_providers::provider::{Provider, provider_for_slug};
use maki_providers::{ProviderUsage, Timeouts};
use maki_storage::blocking;
use maki_storage::id::MakiId;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::models::provider_name;

/// A provider is not asked again while it still owes an answer, so none may owe it
/// for good.
const READ_LIMIT: Duration = Duration::from_secs(30);
const NO_ANSWER: &str = "the provider did not answer in time";
const LOST: &str = "the host lost track of the request";

type Usage = Result<Option<ProviderUsage>, String>;

/// The provider one of the `live` sessions runs `slug` on, so a quota read after
/// a failover reaches the instance that is signed in, else a fresh one.
pub(crate) async fn provider(
    live: &[MakiId],
    slug: &str,
    timeouts: Timeouts,
) -> Result<Arc<dyn Provider>, String> {
    let seeds = live.iter().filter_map(|session| AgentSeed::live(*session));
    let running = seeds
        .map(|seed| seed.model_slot.load_full())
        .find(|slot| *slot.model.provider == *slug);
    if let Some(slot) = running {
        return Ok(Arc::clone(&slot.provider));
    }
    let lookup = slug.to_owned();
    blocking(move || provider_for_slug(&lookup, timeouts))
        .await
        .map(Arc::from)
        .map_err(|e| e.user_message())
}

/// `None` from a provider that has no way to ask.
async fn fetch(provider: Arc<dyn Provider>) -> Usage {
    let usage = provider.fetch_usage().await;
    usage.map_err(|e| e.user_message())
}

/// The provider of the model the session runs on, then those of the models it
/// `billed`. Each is a spec like `provider/model`.
fn used<'a>(current: Option<&'a str>, billed: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut billed: Vec<&str> = billed.collect();
    billed.sort_unstable();
    let specs = current.into_iter().chain(billed);
    let mut slugs: Vec<String> = Vec::new();
    for (slug, _) in specs.filter_map(|spec| spec.split_once('/')) {
        if !slugs.iter().any(|known| known == slug) {
            slugs.push(slug.to_owned());
        }
    }
    slugs
}

/// Whom a session asks.
pub(crate) struct Asked<'a> {
    pub(crate) model: Option<&'a str>,
    /// What the session runs on now, once it is connected.
    pub(crate) slot: Option<Arc<ModelSlot>>,
    pub(crate) billed: Vec<&'a str>,
    /// The sessions of the process.
    pub(crate) live: Vec<MakiId>,
}

pub(crate) struct Quotas {
    timeouts: Timeouts,
    /// Who asked last.
    by: Option<SubscriptionId>,
    providers: Vec<ProviderQuota>,
    reading: JoinSet<(String, Usage)>,
}

impl Quotas {
    pub(crate) fn new(timeouts: Timeouts) -> Self {
        Self {
            timeouts,
            by: None,
            providers: Vec::new(),
            reading: JoinSet::new(),
        }
    }

    /// Who is asked, all of them still loading. `None` if each was asked already and
    /// has yet to answer.
    pub(crate) fn read(
        &mut self,
        asked: Asked<'_>,
        by: &SubscriptionId,
    ) -> Option<Vec<ProviderQuota>> {
        let Asked {
            model,
            slot,
            billed,
            live,
        } = asked;
        let live: Arc<[MakiId]> = live.into();
        let timeouts = self.timeouts;
        let reads = used(model, billed.into_iter()).into_iter().map(|slug| {
            let own = slot
                .as_ref()
                .filter(|slot| *slot.model.provider == *slug)
                .map(|slot| Arc::clone(&slot.provider));
            let (live, asked) = (Arc::clone(&live), slug.clone());
            let read = async move {
                match own {
                    Some(own) => fetch(own).await,
                    None => fetch(provider(&live, &asked, timeouts).await?).await,
                }
            };
            (slug, read)
        });
        self.start(reads, by)
    }

    fn start(
        &mut self,
        reads: impl Iterator<Item = (String, impl Future<Output = Usage> + Send + 'static)>,
        by: &SubscriptionId,
    ) -> Option<Vec<ProviderQuota>> {
        self.by = Some(by.clone());
        let before = mem::take(&mut self.providers);
        let is_owed = |provider: &str| {
            let mut owed = before.iter().filter(|it| it.state == QuotaState::Loading);
            owed.any(|it| it.provider == provider)
        };
        for (provider, read) in reads {
            let is_owed = is_owed(&provider);
            self.providers.push(ProviderQuota {
                provider_name: provider_name(&provider),
                provider: provider.clone(),
                state: QuotaState::Loading,
            });
            if is_owed {
                continue;
            }
            self.reading.spawn(async move {
                let usage = timeout(READ_LIMIT, read).await;
                (provider, usage.unwrap_or_else(|_| Err(NO_ANSWER.into())))
            });
        }
        (self.providers != before).then(|| self.providers.clone())
    }

    /// The whole list again, once one more provider answered, and who asked.
    pub(crate) async fn heard(&mut self) -> (Vec<ProviderQuota>, Option<SubscriptionId>) {
        let Some(read) = self.reading.join_next().await else {
            return pending().await;
        };
        let is_last = self.reading.is_empty();
        let mut answer = read.ok();
        for quota in &mut self.providers {
            if let Some((_, usage)) = answer.take_if(|(slug, _)| *slug == quota.provider) {
                quota.state = state(usage);
            } else if is_last && quota.state == QuotaState::Loading {
                // Its task panicked.
                quota.state = state(Err(LOST.into()));
            }
        }
        (self.providers.clone(), self.by.clone())
    }
}

fn state(usage: Usage) -> QuotaState {
    let ProviderUsage {
        plan,
        limits,
        by_model_today,
    } = match usage {
        Ok(Some(usage)) => usage,
        Ok(None) => return QuotaState::Unsupported,
        Err(message) => return QuotaState::Failed { message },
    };
    let limits = limits.into_iter().map(|limit| QuotaLimit {
        label: limit.label,
        percentage: limit.percentage,
        reset_at: limit.reset_at,
        detail: limit.detail,
    });
    let models_today = by_model_today.into_iter().map(|row| ModelSpend {
        model: row.model,
        input_tokens: row.input_tokens,
        output_tokens: row.output_tokens,
        total_tokens: row.total_tokens,
        spend_microdollars: row.spend_microdollars,
    });
    QuotaState::Ready {
        plan,
        limits: limits.collect(),
        models_today: models_today.collect(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::future::ready;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::FutureExt;
    use futures::future::BoxFuture;
    use maki_agent::headless::Connector;
    use maki_agent::tools::ToolRegistry;
    use maki_config::providers::{ProviderDef, ProvidersConfig};
    use maki_protocol::{
        AskKinds, BackgroundMode, ClientInfo, ClientKind, Command, CommandAck, CommandKey,
        ExcludedTools, OpenSession, Policy, QuestionMode, SessionApi, SessionEvent, SessionId,
        StartConfig, Subscriber,
    };
    use maki_providers::test_support::isolated_home;
    use maki_providers::{
        AgentError, Message, Model, ModelInfo, ProviderEvent, RequestOptions, StreamResponse,
        UsageLimit,
    };
    use maki_storage::StateDir;
    use maki_storage::id::SessionRef;
    use serde_json::Value;
    use tempfile::TempDir;
    use tokio::sync::Semaphore;
    use tokio::sync::mpsc::UnboundedSender;

    use super::*;
    use crate::host::{HostParams, LocalHost};
    use crate::testing::{ScriptedProvider, ScriptedStack, Turn, Watch};

    const CLIENT: &str = "quota-tests";
    const FIRST: &str = "k-1";
    const SECOND: &str = "k-2";
    const THIRD: &str = "k-3";
    const LABEL: &str = "5 hours";
    const REFUSED: &str = "not signed in";
    const READY: &str = "ready";
    const FAILING: &str = "failing";
    const HANGING: &str = "hanging";
    const PANICKING: &str = "panicking";
    const LATER: &str = "later";
    const NOT_ASKED: &str = "nobody of this session asked";
    const NEWS: &str = "a provider that was not asked yet is news";

    fn left() -> ProviderUsage {
        ProviderUsage {
            limits: vec![UsageLimit {
                label: LABEL.into(),
                percentage: Some(40),
                reset_at: None,
                detail: None,
            }],
            ..ProviderUsage::default()
        }
    }

    /// The scripted model, with a quota it tells once for each permit.
    #[derive(Clone)]
    struct Metered {
        model: ScriptedProvider,
        answers: Arc<Semaphore>,
        asked: Arc<AtomicUsize>,
    }

    impl Metered {
        fn new() -> Self {
            Self {
                model: ScriptedProvider::new(vec![Turn::Text(READY)]),
                answers: Arc::new(Semaphore::new(0)),
                asked: Arc::default(),
            }
        }
    }

    impl Provider for Metered {
        fn stream_message<'a>(
            &'a self,
            model: &'a Model,
            messages: &'a [Message],
            system: &'a str,
            tools: &'a Value,
            event_tx: &'a UnboundedSender<ProviderEvent>,
            opts: RequestOptions,
            session: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            let scripted = &self.model;
            scripted.stream_message(model, messages, system, tools, event_tx, opts, session)
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            self.model.list_models()
        }

        fn fetch_usage(&self) -> BoxFuture<'_, Result<Option<ProviderUsage>, AgentError>> {
            Box::pin(async {
                self.asked.fetch_add(1, Ordering::SeqCst);
                self.answers.acquire().await.unwrap().forget();
                Ok(Some(left()))
            })
        }
    }

    impl Connector for Metered {
        fn connect<'a>(
            &'a self,
            _model: &'a mut Model,
            _timeouts: Timeouts,
        ) -> BoxFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
            let provider: Arc<dyn Provider> = Arc::new(self.clone());
            Box::pin(ready(Ok(provider)))
        }
    }

    struct Rig {
        host: LocalHost,
        cwd: TempDir,
        _state: TempDir,
    }

    impl Rig {
        fn new(provider: Metered) -> Self {
            let state = TempDir::new().unwrap();
            let stack = ScriptedStack::with_registry(provider, Arc::new(ToolRegistry::new()));
            let storage = StateDir::from_path(state.path().to_path_buf());
            Self {
                host: LocalHost::new(HostParams::new(Arc::new(stack), storage)),
                cwd: TempDir::new().unwrap(),
                _state: state,
            }
        }

        async fn open(&self) -> (SessionId, Watch) {
            let open = OpenSession::New {
                id: None,
                cwd: self.cwd.path().to_path_buf(),
                policy: Policy {
                    background: BackgroundMode::Blocking,
                    questions: QuestionMode::Excluded,
                    tools: ExcludedTools::default(),
                },
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            };
            let session = self.host.open(open).await.unwrap().id;
            let watch = self.watch(&session).await;
            (session, watch)
        }

        async fn watch(&self, session: &SessionId) -> Watch {
            let subscriber = Subscriber {
                asks: AskKinds::default(),
                client: ClientInfo {
                    name: CLIENT.into(),
                    version: CLIENT.into(),
                    kind: ClientKind::Tui,
                },
            };
            Watch::attach(&self.host, session, subscriber).await
        }

        async fn read(&self, watch: &Watch, key: &str) {
            let key = CommandKey(key.into());
            let sent = self.host.send(&watch.id, key, Command::ReadQuota);
            assert_eq!(sent.await, Ok(CommandAck::Accepted));
        }
    }

    fn quotas(watch: &Watch) -> usize {
        let events = watch.seen.iter();
        events
            .filter(|told| matches!(told.event, SessionEvent::Quota { .. }))
            .count()
    }

    async fn answered(watch: &mut Watch) {
        while watch.view.quota.first().map(|quota| &quota.state) != Some(&state(Ok(Some(left())))) {
            watch.find(|_| Some(())).await;
        }
    }

    /// The provider answers only after both were acked. A read after that asks
    /// again.
    #[tokio::test]
    async fn two_reads_join() {
        let provider = Metered::new();
        let rig = Rig::new(provider.clone());
        let (session, mut watch) = rig.open().await;
        rig.read(&watch, FIRST).await;
        rig.read(&watch, SECOND).await;
        watch.ready();
        assert_eq!(watch.view.quota[0].state, QuotaState::Loading);

        provider.answers.add_permits(1);
        answered(&mut watch).await;
        assert_eq!(quotas(&watch), 2);
        assert_eq!(provider.asked.load(Ordering::SeqCst), 1);
        let late = rig.watch(&session).await;
        assert_eq!(late.view.quota, watch.view.quota);

        rig.read(&watch, THIRD).await;
        provider.answers.add_permits(1);
        watch.ready();
        answered(&mut watch).await;
        assert_eq!(provider.asked.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn only_the_session_that_asked_hears_of_it() {
        let provider = Metered::new();
        provider.answers.add_permits(1);
        let rig = Rig::new(provider);
        let ((_, mut first), (session, mut second)) = (rig.open().await, rig.open().await);
        assert!(first.view.quota.is_empty(), "{NOT_ASKED}");
        rig.read(&first, FIRST).await;
        answered(&mut first).await;

        // Whatever it was told is on its stream once the close returned.
        rig.host.close(session).await.unwrap();
        second.ready();
        assert_eq!(quotas(&second), 0, "{NOT_ASKED}");
    }

    /// The paused clock moves on once only the hanging one is left.
    #[tokio::test(start_paused = true)]
    async fn one_provider_hides_no_other() {
        let mut quotas = Quotas::new(Timeouts::default());
        let reads: Vec<(String, BoxFuture<'static, Usage>)> = vec![
            (HANGING.into(), pending().boxed()),
            (FAILING.into(), ready(Err(REFUSED.into())).boxed()),
            (PANICKING.into(), async { panic!("{PANICKING}") }.boxed()),
            (READY.into(), ready(Ok(Some(left()))).boxed()),
        ];
        let by = SubscriptionId(CLIENT.into());
        let told = quotas.start(reads.into_iter(), &by).expect(NEWS);
        assert!(told.iter().all(|quota| quota.state == QuotaState::Loading));

        let mut last = told;
        while !quotas.reading.is_empty() {
            let (told, sender) = quotas.heard().await;
            assert_eq!(sender.as_ref(), Some(&by));
            last = told;
        }
        let failed = |message: &str| QuotaState::Failed {
            message: message.into(),
        };
        let expected = [
            (HANGING, failed(NO_ANSWER)),
            (FAILING, failed(REFUSED)),
            (PANICKING, failed(LOST)),
            (READY, state(Ok(Some(left())))),
        ];
        let expected = expected.map(|(provider, state)| ProviderQuota {
            provider: provider.into(),
            provider_name: None,
            state,
        });
        assert_eq!(last, expected);
        assert!(quotas.heard().now_or_never().is_none());
    }

    fn answers(provider: &str) -> (String, BoxFuture<'static, Usage>) {
        (provider.to_owned(), ready(Ok(Some(left()))).boxed())
    }

    fn hangs() -> (String, BoxFuture<'static, Usage>) {
        (HANGING.to_owned(), pending().boxed())
    }

    /// The user reloads while one provider hangs, or picks a model of another one. A
    /// provider that still owes an answer is not asked twice.
    #[tokio::test]
    async fn a_read_asks_all_but_those_that_owe_an_answer() {
        let mut quotas = Quotas::new(Timeouts::default());
        let by = SubscriptionId(CLIENT.into());
        let states = |told: Vec<ProviderQuota>| -> Vec<(String, QuotaState)> {
            let told = told.into_iter();
            told.map(|quota| (quota.provider, quota.state)).collect()
        };
        let loading = |provider: &str| (provider.to_owned(), QuotaState::Loading);
        let answered = |provider: &str| (provider.to_owned(), state(Ok(Some(left()))));

        let first = [hangs(), answers(READY)];
        quotas.start(first.into_iter(), &by).expect(NEWS);
        let (told, _) = quotas.heard().await;
        assert_eq!(states(told), [loading(HANGING), answered(READY)]);

        let second = [hangs(), answers(READY), answers(LATER)];
        let told = quotas.start(second.into_iter(), &by).expect(NEWS);
        let all = [HANGING, READY, LATER];
        assert_eq!(states(told), all.map(loading));
        assert_eq!(quotas.reading.len(), all.len());
        quotas.heard().await;
        let (told, _) = quotas.heard().await;
        let expected = [loading(HANGING), answered(READY), answered(LATER)];
        assert_eq!(states(told), expected);

        assert!(quotas.start([hangs()].into_iter(), &by).is_some());
        assert!(quotas.start([hangs()].into_iter(), &by).is_none());
        assert_eq!(quotas.reading.len(), 1);
    }

    /// Told ahead of the answer, so the name does not change as that comes in.
    #[tokio::test]
    async fn a_provider_is_told_with_its_name() {
        let _home = isolated_home();
        let def = ProviderDef {
            display_name: Some(LABEL.into()),
            ..ProviderDef::default()
        };
        let config = ProvidersConfig {
            providers: HashMap::from([(READY.to_owned(), def)]),
        };
        config.save().unwrap();

        let mut quotas = Quotas::new(Timeouts::default());
        let read = (READY.to_owned(), ready(Ok(Some(left()))));
        let by = SubscriptionId(CLIENT.into());
        let told = quotas.start([read].into_iter(), &by).expect(NEWS);
        assert_eq!(told[0].provider_name.as_deref(), Some(LABEL));
        assert_eq!(
            quotas.heard().await.0[0].provider_name,
            told[0].provider_name
        );
    }

    #[test]
    fn each_provider_is_asked_once_and_the_current_one_first() {
        let billed = ["zai/b", "anthropic/a", "zai/a", "zai/x/y"];
        assert_eq!(
            used(Some("zai/a"), billed.into_iter()),
            ["zai", "anthropic"]
        );
        assert_eq!(used(None, billed.into_iter()), ["anthropic", "zai"]);
    }
}
