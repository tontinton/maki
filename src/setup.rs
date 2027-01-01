use std::collections::HashSet;
use std::fmt::{self, Display};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use color_eyre::Result;
use color_eyre::eyre::{Context, bail, eyre};

use maki_config::providers::all_builtins;
use maki_config::{ModelPolicy, ProviderConfig, SessionDefaults};
use maki_providers::model::{Model, ModelError, ModelTier};
use maki_providers::provider::provider_for_slug;
use maki_providers::spec::ProviderRegistry;
use maki_providers::{AgentError, Timeouts, custom, plugin};
use maki_storage::log::RotatingFileWriter;
use maki_storage::model::{read_model, read_thinking};
use maki_storage::{StateDir, eprintln};
use serde_json::Value;
use tracing::{Event, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, MakeWriter};
use tracing_subscriber::registry::LookupSpan;

use crate::provider_scripts;

const LOG_ENV: &str = "MAKI_LOG";
const LOG_ENV_SHARED: &str = "RUST_LOG";
const DEFAULT_LOG_LEVEL: LevelFilter = LevelFilter::INFO;

const PROVIDER_PRIORITY: &[&str] = &[
    "anthropic",
    "openai",
    "xai",
    "copilot",
    "zai",
    "synthetic",
    "deepseek",
    "regolo",
];
const STARTUP_TIERS: [ModelTier; 2] = [ModelTier::Strong, ModelTier::Medium];

/// Nobody logged in to a provider yet, the one failure here that a login fixes.
#[derive(Debug, thiserror::Error)]
#[error(
    "no provider available - set an API key (e.g. ANTHROPIC_API_KEY), run `maki auth login`, or use -m to specify a model{policy_note}\n\nSee https://maki.sh/docs/providers/ for setup instructions"
)]
pub struct NoProvider {
    policy_note: &'static str,
}

/// The model to start on, plus a warning when the saved one had to be skipped.
/// A saved model the policy excludes is skipped quietly, as the user chose that.
/// Logging is not up this early, so the caller has to show the warning.
pub async fn resolve_model(
    explicit: Option<&str>,
    provider_config: &ProviderConfig,
    storage: &StateDir,
) -> Result<(Model, Option<String>)> {
    let policy = &provider_config.model_policy;
    if let Some(spec) = explicit {
        if !policy.allows(spec) {
            return Err(eyre!(
                "model {spec:?} is not allowed by provider model policy"
            ));
        }
        let model = from_spec_or_warm_catalog(spec)
            .await
            .context("invalid --model spec")?;
        return Ok((model, None));
    }
    let Some(spec) = read_model(storage).filter(|spec| policy.allows(spec)) else {
        return Ok((fallback_model(provider_config).await?, None));
    };
    let skipped = match saved_model(&spec).await {
        Ok(model) => return Ok((model, None)),
        Err(reason) => format!("saved model {spec} unavailable ({reason:#})"),
    };
    match fallback_model(provider_config).await {
        Ok(model) => {
            let warning = format!("{skipped}, using {}", model.spec());
            Ok((model, Some(warning)))
        }
        Err(error) => Err(error.wrap_err(skipped)),
    }
}

async fn saved_model(spec: &str) -> Result<Model> {
    let model = from_spec_or_warm_catalog(spec).await?;
    provider_ready(&model.provider)?;
    Ok(model)
}

async fn fallback_model(provider_config: &ProviderConfig) -> Result<Model> {
    let policy = &provider_config.model_policy;
    if let Some(spec) = provider_config.default_model.as_deref() {
        if !policy.allows(spec) {
            return Err(eyre!(
                "default model {spec:?} is not allowed by provider model policy"
            ));
        }
        return from_spec_or_warm_catalog(spec)
            .await
            .context("invalid default_model in config");
    }
    auto_detect_model(policy).ok_or_else(|| {
        if excludes_every_candidate(policy) {
            return eyre!(
                "no model to start on - the allowed_models/excluded_models policy excludes every candidate, check it for a typo or use -m to specify an allowed model"
            );
        }
        let policy_note = if policy.is_restrictive() {
            "\nnote: an allowed_models/excluded_models policy is active and may exclude every candidate"
        } else {
            ""
        };
        NoProvider { policy_note }.into()
    })
}

/// A plugin provider that gets credentials from a hook resolves them on its
/// first request, so being registered is enough here: broken credentials fail
/// that request instead of quietly switching providers.
pub fn provider_ready(slug: &str) -> Result<(), AgentError> {
    provider_for_slug(slug, Timeouts::default()).map(drop)
}

/// `always_thinking` pins the level. Without it, a fresh session starts at
/// whatever `/thinking` last set, the way the model comes back too; a model
/// that cannot run that level clamps it when the session loads.
pub fn remember_thinking(defaults: &mut SessionDefaults, storage: &StateDir) {
    if defaults.thinking.is_none() {
        defaults.thinking = read_thinking(storage);
    }
}

async fn from_spec_or_warm_catalog(spec: &str) -> Result<Model> {
    let result = Model::from_spec_or_warm_catalog(spec).await;
    if let Err(ModelError::UnsupportedProvider(slug)) = &result
        && let Some(hint) = provider_scripts::unknown_provider_hint(slug)
    {
        bail!(hint);
    }
    Ok(result?)
}

fn auto_detect_model(policy: &ModelPolicy) -> Option<Model> {
    let mut checked = HashSet::new();
    startup_models()
        .filter(|model| policy.allows(&model.spec()))
        .find(|model| {
            checked.insert(Arc::clone(&model.provider)) && provider_ready(&model.provider).is_ok()
        })
}

/// A login saves the default model of its provider or plan, or makes one of
/// [`startup_models`] ready. A typo in `allowed_models` can exclude them all,
/// and then no login helps.
fn excludes_every_candidate(policy: &ModelPolicy) -> bool {
    let mut saved_by_login = all_builtins().into_iter().flat_map(|builtin| {
        let plans = builtin.plans.unwrap_or_default().iter();
        plans
            .filter_map(|(_, plan)| plan.default_model)
            .chain(builtin.default_model)
    });
    // Aperture's default is empty, and `*/*` does not exclude that.
    !saved_by_login.any(|spec| !spec.is_empty() && policy.allows(spec))
        && !startup_models().any(|model| policy.allows(&model.spec()))
}

/// What maki picks from when nobody chose a model, best first.
fn startup_models() -> impl Iterator<Item = Model> {
    STARTUP_TIERS
        .into_iter()
        .flat_map(|tier| {
            PROVIDER_PRIORITY
                .iter()
                .map(move |slug| Model::from_tier(slug, tier))
        })
        .filter_map(Result::ok)
        .chain(user_provider_models())
}

/// Lua plugin providers, then `providers.toml` entries. They come after the
/// prioritised slugs so a key in the environment still wins. Plugins come
/// sorted by slug, so startup picks the same provider every run.
fn user_provider_models() -> impl Iterator<Item = Model> {
    let plugins = plugin::specs()
        .into_iter()
        .flat_map(|spec| STARTUP_TIERS.map(|tier| Model::from_tier_dynamic(spec.slug, tier)));
    let custom = custom::startup_specs(&STARTUP_TIERS)
        .into_iter()
        .map(|spec| Model::from_spec(&spec));
    plugins.chain(custom).filter_map(Result::ok)
}

/// Built-in slugs keep their compiled protocol, model catalog and auth wiring,
/// so a `providers.toml` entry setting those fields is only partly honored
/// (#597). Local endpoints read some of them, see `ignored_builtin_fields`. A bundled plugin's slug counts once its declaration registered,
/// since it keeps the slug over a `protocol` the same way. Call this after
/// `init_logging` and the bundled load, or the warning has nowhere to go and
/// no declaration to check.
pub fn warn_ignored_provider_fields() {
    for (slug, def) in &maki_config::providers::ProvidersConfig::load().providers {
        if !ProviderRegistry::is_shipped(slug) || ProviderRegistry::get(slug).is_none() {
            continue;
        }
        let ignored = maki_config::providers::ignored_builtin_fields(slug, def);
        if ignored.is_empty() {
            continue;
        }
        tracing::warn!(
            slug,
            fields = %ignored.join(", "),
            "providers.toml entry for built-in provider ignores these fields \
             (base_url/plan/api_key still apply), use a custom slug to set \
             protocol or models"
        );
    }
}

pub fn install_panic_log_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload_as_str().unwrap_or("unknown panic payload");
        let location = info.location().map(|l| l.to_string());
        tracing::error!(
            panic.payload = %payload,
            panic.location = location.as_deref().unwrap_or("<unknown>"),
            "panic occurred"
        );
        prev(info);
    }));
}

/// Telemetry is opt-in and must never stop maki from starting, so a bad
/// setting is a warning in the log, not an error to the user. Call this after
/// `init_logging` or the warning has nowhere to go.
pub fn init_telemetry(config: &maki_config::TelemetryConfig) {
    if let Err(error) = maki_otel::init(config) {
        tracing::warn!(%error, "telemetry disabled");
    }
}

/// Headless runs without a session id still count, they just stay
/// unattributed.
pub fn report_session_start(start_type: &'static str, session_id: Option<impl Display>) {
    let id = session_id.map(|id| id.to_string());
    maki_otel::emit::session_started(start_type, id.as_deref());
}

/// The writer every event goes through.
///
/// A bare `Mutex` would do, except `tracing_subscriber`'s blanket impl unwraps
/// the poison, so a single panic raised while a line was being written turned
/// every later log call into a panic of its own. Taking the guard back out of
/// the poison keeps a wounded process writing its own post mortem.
struct SharedWriter(Mutex<RotatingFileWriter>);

struct SharedGuard<'a>(MutexGuard<'a, RotatingFileWriter>);

impl Write for SharedGuard<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl<'a> MakeWriter<'a> for SharedWriter {
    type Writer = SharedGuard<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        SharedGuard(self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// `MAKI_LOG` is ours and is taken literally, `MAKI_LOG=off` included.
///
/// `RUST_LOG` belongs to every Rust program on the machine, and `EnvFilter`
/// drops any target no directive names, so a `RUST_LOG=other_crate=debug` left
/// in a shell profile for an unrelated project silenced maki entirely. We still
/// read it, and a value that names a level decides ours, but a value that only
/// lists other people's targets gets our level added underneath, so a foreign
/// variable can add to our logs and never take them away.
fn log_filter() -> EnvFilter {
    let read = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    build_log_filter(read(LOG_ENV).as_deref(), read(LOG_ENV_SHARED).as_deref())
}

/// Pure core of `log_filter`, so tests never have to set a process wide
/// variable and race every other test in the binary.
fn build_log_filter(ours: Option<&str>, shared: Option<&str>) -> EnvFilter {
    for (name, value, is_ours) in [(LOG_ENV, ours, true), (LOG_ENV_SHARED, shared, false)] {
        let Some(value) = value else {
            continue;
        };
        match EnvFilter::builder().parse(value) {
            Ok(filter) if is_ours || sets_a_level(value) => return filter,
            Ok(filter) => return filter.add_directive(DEFAULT_LOG_LEVEL.into()),
            Err(error) => eprintln!("maki: ignoring {name}={value:?}: {error}"),
        }
    }
    EnvFilter::default().add_directive(DEFAULT_LOG_LEVEL.into())
}

/// Whether a filter string carries a bare level such as `debug`, as opposed to
/// only per target directives like `foo=debug`.
///
/// Empty pieces are skipped here, as `EnvFilter` skips them too. `LevelFilter`
/// reads an empty string as `error`, so the trailing comma in
/// `RUST_LOG=other_crate=debug,` would look like a level and cost us the log.
fn sets_a_level(value: &str) -> bool {
    value
        .split(',')
        .map(str::trim)
        .any(|part| !part.is_empty() && part.parse::<LevelFilter>().is_ok())
}

struct ProjectJson<E> {
    inner: E,
    project: Value,
}

impl<S, N, E> FormatEvent<S, N> for ProjectJson<E>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
    E: FormatEvent<S, N>,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let mut line = String::new();
        self.inner
            .format_event(ctx, Writer::new(&mut line), event)?;
        // Keep the JSON formatter's fields and spans verbatim instead of
        // parsing and serializing every event a second time.
        let fields = line.strip_prefix('{').ok_or(fmt::Error)?;
        write!(writer, "{{\"project\":{},{}", self.project, fields)
    }
}

/// Logging is the first thing to set up and the last thing allowed to stop the
/// program, but a failure here used to be swallowed whole, so an unwritable log
/// dir looked exactly like an idle one: no logs, no reason, no clue.
pub fn init_logging(storage_config: &maki_config::StorageConfig, project: &Path) {
    let writer =
        match RotatingFileWriter::new(storage_config.max_log_bytes, storage_config.max_log_files) {
            Ok(writer) => writer,
            Err(error) => {
                eprintln!("maki: logging disabled, cannot open the log file: {error}");
                return;
            }
        };
    tracing_subscriber::fmt()
        .json()
        // The config belongs to the launch project even after `/cd`. Binding
        // it here also covers worker threads without carrying a span to each.
        .map_event_format(|inner| ProjectJson {
            inner,
            project: project.to_string_lossy().into_owned().into(),
        })
        .with_env_filter(log_filter())
        .with_writer(SharedWriter(Mutex::new(writer)))
        .init();
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Seek};
    use std::sync::Arc;
    use std::thread;

    use maki_config::{ModelPolicy, ProviderConfig};
    use maki_storage::StateDir;
    use maki_storage::model::persist_model;
    use serde_json::Value;
    use test_case::test_case;

    use super::{DEFAULT_LOG_LEVEL, NoProvider, ProjectJson, build_log_filter, resolve_model};

    const FOREIGN: &str = "other_crate=debug";
    const FOREIGN_EMPTY_PIECES: &str = ",other_crate=debug,,";
    const BROKEN: &str = "not a directive=!!";
    const PROJECT: &str = "/workspace/项目 \"quoted\"\\path";
    const SPAN: &str = "turn";
    const MESSAGE: &str = "tool finished\nwith output";
    const SESSION: u64 = 7;
    const BYTES: u64 = 42;
    const WORKER_PLUGIN: &str = "background";
    const ALLOWED_MODEL: &str = "anthropic/claude-opus-4-8";
    const EXCLUDED_MODEL: &str = "openai/gpt-5";

    #[tokio::test]
    async fn saved_model_excluded_by_policy_falls_back_without_warning() {
        let dir = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(dir.path().to_path_buf());
        persist_model(&storage, EXCLUDED_MODEL);
        let config = ProviderConfig {
            default_model: Some(ALLOWED_MODEL.into()),
            model_policy: ModelPolicy::new(&[], &[EXCLUDED_MODEL.into()]).unwrap(),
            ..ProviderConfig::default()
        };

        let (model, warning) = resolve_model(None, &config, &storage).await.unwrap();

        assert_eq!(model.spec(), ALLOWED_MODEL);
        assert_eq!(warning, None);
    }

    #[test_case("anthropic/*", "", true ; "a_provider_maki_picks_by_itself")]
    #[test_case("google/*", "", true ; "a_provider_only_its_login_picks")]
    #[test_case("zai/glm-5.4", "", true ; "a_model_only_the_login_to_a_plan_picks")]
    #[test_case("anthropc/*", "", false ; "a_typo")]
    #[test_case("*", "*/*", false ; "everything_excluded")]
    #[tokio::test]
    async fn a_login_is_missing_only_if_the_policy_leaves_a_candidate(
        allowed: &str,
        excluded: &str,
        helps: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let storage = StateDir::from_path(dir.path().to_path_buf());
        let config = ProviderConfig {
            model_policy: ModelPolicy::new(&[allowed.into()], &[excluded.into()]).unwrap(),
            ..ProviderConfig::default()
        };

        // Whoever runs this may have a key, and then there is a model.
        let login_helps = match resolve_model(None, &config, &storage).await {
            Ok(_) => true,
            Err(error) => error.is::<NoProvider>(),
        };

        assert_eq!(login_helps, helps);
    }

    #[test]
    fn project_tags_span_scoped_and_unscoped_worker_logs() {
        let output = Arc::new(tempfile::tempfile().unwrap());
        let subscriber = tracing_subscriber::fmt()
            .json()
            .map_event_format(|inner| ProjectJson {
                inner,
                project: PROJECT.into(),
            })
            .with_writer(Arc::clone(&output))
            .finish();
        let dispatch = tracing::Dispatch::new(subscriber);

        tracing::dispatcher::with_default(&dispatch, || {
            let _span = tracing::info_span!(SPAN, session = SESSION).entered();
            tracing::info!(success = true, bytes = BYTES, "{MESSAGE}");
        });
        thread::spawn(move || {
            tracing::dispatcher::with_default(&dispatch, || {
                tracing::warn!(plugin = WORKER_PLUGIN, "{MESSAGE}");
            });
        })
        .join()
        .unwrap();

        let mut reader = output.try_clone().unwrap();
        reader.rewind().unwrap();
        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        let records: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        for record in &records {
            assert_eq!(record["project"], PROJECT);
            assert_eq!(record["fields"]["message"], MESSAGE);
            assert!(record["timestamp"].is_string());
            assert_eq!(record["target"], module_path!());
        }
        assert_eq!(records[0]["level"], "INFO");
        assert_eq!(records[0]["fields"]["success"], true);
        assert_eq!(records[0]["fields"]["bytes"], BYTES);
        assert_eq!(records[0]["span"]["name"], SPAN);
        assert_eq!(records[0]["spans"][0]["session"], SESSION);
        assert_eq!(records[1]["level"], "WARN");
        assert_eq!(records[1]["fields"]["plugin"], WORKER_PLUGIN);
        assert!(records[1].get("span").is_none());
    }

    #[test_case(None, None, "info" ; "nothing_set_logs_at_info")]
    #[test_case(Some("warn"), None, "warn" ; "our_variable_wins")]
    #[test_case(Some("off"), None, "off" ; "our_variable_can_silence_us")]
    #[test_case(Some("warn"), Some("trace"), "warn" ; "our_variable_beats_the_shared_one")]
    #[test_case(None, Some("debug"), "debug" ; "shared_variable_with_a_level_is_taken_as_is")]
    #[test_case(None, Some(FOREIGN), "info" ; "foreign_directive_cannot_silence_us")]
    #[test_case(None, Some(FOREIGN_EMPTY_PIECES), "info" ; "empty_pieces_are_not_a_level")]
    #[test_case(None, Some(BROKEN), "info" ; "unparsable_value_falls_back")]
    fn log_filter_keeps_our_own_logs_alive(
        ours: Option<&str>,
        shared: Option<&str>,
        expected: &str,
    ) {
        let rendered = build_log_filter(ours, shared).to_string();
        assert!(
            rendered.split(',').any(|d| d == expected),
            "{ours:?} + {shared:?} rendered as {rendered:?}, wanted {expected:?}"
        );
    }

    #[test]
    fn foreign_directive_is_kept_alongside_our_level() {
        let rendered = build_log_filter(None, Some(FOREIGN)).to_string();
        assert!(rendered.contains(FOREIGN), "{FOREIGN} was dropped");
        assert!(rendered.contains(&DEFAULT_LOG_LEVEL.to_string()));
    }
}
