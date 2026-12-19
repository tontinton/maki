//! Builds the SDK providers. The SDK reads its own environment variables, so
//! this only covers what it leaves open: a gRPC exporter needs a runtime and
//! TLS roots, the generic headers are merged under a signal's own, and values
//! that would hang or exhaust the process are rejected.

use std::borrow::Cow;
use std::collections::HashMap;
use std::env;
use std::str::FromStr;
use std::time::Duration;

use http::{HeaderMap, HeaderValue};
use opentelemetry_otlp::tonic_types::metadata::MetadataMap;
use opentelemetry_otlp::tonic_types::transport::ClientTlsConfig;
use opentelemetry_otlp::{
    LogExporter, MetricExporter, OTEL_EXPORTER_OTLP_ENDPOINT, OTEL_EXPORTER_OTLP_HEADERS,
    OTEL_EXPORTER_OTLP_INSECURE, OTEL_EXPORTER_OTLP_LOGS_ENDPOINT, OTEL_EXPORTER_OTLP_LOGS_HEADERS,
    OTEL_EXPORTER_OTLP_LOGS_INSECURE, OTEL_EXPORTER_OTLP_LOGS_PROTOCOL,
    OTEL_EXPORTER_OTLP_METRICS_ENDPOINT, OTEL_EXPORTER_OTLP_METRICS_HEADERS,
    OTEL_EXPORTER_OTLP_METRICS_INSECURE, OTEL_EXPORTER_OTLP_METRICS_PROTOCOL,
    OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE, OTEL_EXPORTER_OTLP_PROTOCOL,
    OTEL_EXPORTER_OTLP_PROTOCOL_GRPC, OTEL_EXPORTER_OTLP_PROTOCOL_HTTP_JSON,
    OTEL_EXPORTER_OTLP_PROTOCOL_HTTP_PROTOBUF, WithHttpConfig, WithTonicConfig,
};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::{
    BatchConfig, BatchConfigBuilder, BatchLogProcessor, LogExporter as SdkLogExporter,
    OTEL_BLRP_MAX_QUEUE_SIZE, OTEL_BLRP_SCHEDULE_DELAY, SdkLoggerProvider,
};
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::{
    OTEL_METRIC_EXPORT_INTERVAL, PeriodicReader, SdkMeterProvider, Temporality,
};
use percent_encoding::percent_decode_str;

use crate::InitError;
use crate::console::{ConsoleLogs, ConsoleMetrics};
use crate::resource;
use crate::settings::{Exporter, InvalidSetting, Settings};

/// Claude Code's name for `OTEL_BLRP_SCHEDULE_DELAY`, which the SDK does not
/// read, so maki does and it wins over the standard one.
const ENV_LOGS_EXPORT_INTERVAL: &str = "OTEL_LOGS_EXPORT_INTERVAL";

/// The SDK allocates the event queue up front, so a huge
/// `OTEL_BLRP_MAX_QUEUE_SIZE` would cost gigabytes or panic at startup.
const MAX_LOGS_QUEUE_SIZE: usize = 65_536;
/// Claude Code's default, unlike the SDK's cumulative, which would keep every
/// session's series in a long-running ACP process until the SDK's limit of 2000
/// per metric.
const DEFAULT_TEMPORALITY: Temporality = Temporality::Delta;

const PROTOCOLS: [&str; 3] = [
    OTEL_EXPORTER_OTLP_PROTOCOL_GRPC,
    OTEL_EXPORTER_OTLP_PROTOCOL_HTTP_PROTOBUF,
    OTEL_EXPORTER_OTLP_PROTOCOL_HTTP_JSON,
];
const SCHEME_SEPARATOR: &str = "://";
const TLS_SCHEME: &str = "https";
const INSECURE_TRUE: &str = "true";
const HEADER_SEPARATOR: char = ',';
const HEADER_KEY_VALUE: char = '=';
const EXPECTED_TEMPORALITY: &str = "cumulative, delta or lowmemory";
const EXPECTED_QUEUE_SIZE: &str = "at most 65536";
const EXPECTED_INTERVAL: &str = "above 0";

type Providers = (Option<SdkMeterProvider>, Option<SdkLoggerProvider>);

/// Applies a builder call only for a value that is set.
pub(crate) trait Set: Sized {
    fn set<T>(self, value: Option<T>, call: impl FnOnce(Self, T) -> Self) -> Self {
        match value {
            Some(value) => call(self, value),
            None => self,
        }
    }
}

impl<B> Set for B {}

#[derive(Clone, Copy)]
enum Signal {
    Metrics,
    Logs,
}

impl Signal {
    /// The signal's variable first, as the SDK reads them.
    fn env(self, var: OtlpVar) -> [&'static str; 2] {
        let own = match (self, var) {
            (Self::Metrics, OtlpVar::Protocol) => OTEL_EXPORTER_OTLP_METRICS_PROTOCOL,
            (Self::Metrics, OtlpVar::Endpoint) => OTEL_EXPORTER_OTLP_METRICS_ENDPOINT,
            (Self::Metrics, OtlpVar::Headers) => OTEL_EXPORTER_OTLP_METRICS_HEADERS,
            (Self::Metrics, OtlpVar::Insecure) => OTEL_EXPORTER_OTLP_METRICS_INSECURE,
            (Self::Logs, OtlpVar::Protocol) => OTEL_EXPORTER_OTLP_LOGS_PROTOCOL,
            (Self::Logs, OtlpVar::Endpoint) => OTEL_EXPORTER_OTLP_LOGS_ENDPOINT,
            (Self::Logs, OtlpVar::Headers) => OTEL_EXPORTER_OTLP_LOGS_HEADERS,
            (Self::Logs, OtlpVar::Insecure) => OTEL_EXPORTER_OTLP_LOGS_INSECURE,
        };
        let generic = match var {
            OtlpVar::Protocol => OTEL_EXPORTER_OTLP_PROTOCOL,
            OtlpVar::Endpoint => OTEL_EXPORTER_OTLP_ENDPOINT,
            OtlpVar::Headers => OTEL_EXPORTER_OTLP_HEADERS,
            OtlpVar::Insecure => OTEL_EXPORTER_OTLP_INSECURE,
        };
        [own, generic]
    }
}

#[derive(Clone, Copy)]
enum OtlpVar {
    Protocol,
    Endpoint,
    Headers,
    Insecure,
}

/// Which HTTP flavour is the SDK's pick.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Transport {
    Grpc,
    Http,
}

/// What one signal's OTLP exporter gets in code. The rest is the SDK's.
struct Otlp {
    signal: Signal,
    headers: HashMap<String, String>,
}

pub(crate) fn providers(settings: &Settings) -> Result<Providers, InitError> {
    let resource = resource::build();
    Ok((
        meter_provider(&settings.metrics_exporters, resource.clone())?,
        logger_provider(&settings.logs_exporters, resource)?,
    ))
}

fn meter_provider(
    exporters: &[Exporter],
    resource: Resource,
) -> Result<Option<SdkMeterProvider>, InitError> {
    if exporters.is_empty() {
        return Ok(None);
    }
    let interval = interval(&[OTEL_METRIC_EXPORT_INTERVAL])?;
    let temporality = temporality();
    let mut builder = SdkMeterProvider::builder().with_resource(resource);
    for exporter in exporters {
        builder = match exporter {
            Exporter::Console => {
                builder.with_reader(periodic_reader(ConsoleMetrics(temporality), interval))
            }
            Exporter::Otlp => {
                builder.with_reader(periodic_reader(otlp_metrics(temporality)?, interval))
            }
        };
    }
    Ok(Some(builder.build()))
}

/// Set explicitly, so the console exporter, which does not read the variable,
/// gets the same one. An invalid variable falls back to the default with a
/// warning, as the SDK's own lookup does.
fn temporality() -> Temporality {
    let env = OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE;
    env::var(env)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map_or(DEFAULT_TEMPORALITY, |value| {
            value.parse().unwrap_or_else(|()| {
                tracing::warn!(
                    otel.env = env,
                    otel.value = value,
                    otel.expected = EXPECTED_TEMPORALITY,
                    "invalid metrics temporality, using delta"
                );
                DEFAULT_TEMPORALITY
            })
        })
}

fn periodic_reader<E: PushMetricExporter>(
    exporter: E,
    interval: Option<Duration>,
) -> PeriodicReader<E> {
    PeriodicReader::builder(exporter)
        .set(interval, |builder, interval| {
            builder.with_interval(interval)
        })
        .build()
}

fn logger_provider(
    exporters: &[Exporter],
    resource: Resource,
) -> Result<Option<SdkLoggerProvider>, InitError> {
    if exporters.is_empty() {
        return Ok(None);
    }
    let mut builder = SdkLoggerProvider::builder().with_resource(resource);
    for exporter in exporters {
        builder = builder.with_log_processor(match exporter {
            Exporter::Console => batch_processor(ConsoleLogs::default())?,
            Exporter::Otlp => batch_processor(otlp_logs()?)?,
        });
    }
    Ok(Some(builder.build()))
}

fn batch_processor<E: SdkLogExporter + 'static>(
    exporter: E,
) -> Result<BatchLogProcessor, InvalidSetting> {
    Ok(BatchLogProcessor::builder(exporter)
        .with_batch_config(batch_config()?)
        .build())
}

fn batch_config() -> Result<BatchConfig, InvalidSetting> {
    let queue_size = env_parsed::<usize>(&[OTEL_BLRP_MAX_QUEUE_SIZE]);
    if let Some((key, size)) = queue_size.filter(|&(_, size)| size > MAX_LOGS_QUEUE_SIZE) {
        return Err(InvalidSetting::new(
            key,
            &size.to_string(),
            EXPECTED_QUEUE_SIZE,
        ));
    }
    let delay = interval(&[ENV_LOGS_EXPORT_INTERVAL, OTEL_BLRP_SCHEDULE_DELAY])?;
    Ok(BatchConfigBuilder::default()
        .set(delay, BatchConfigBuilder::with_scheduled_delay)
        .build())
}

/// Rejects zero, at which the SDK's export thread never sleeps and pins a
/// core.
fn interval(env_keys: &[&'static str]) -> Result<Option<Duration>, InvalidSetting> {
    match env_parsed(env_keys) {
        Some((key, 0)) => Err(InvalidSetting::new(key, "0", EXPECTED_INTERVAL)),
        found => Ok(found.map(|(_, ms)| Duration::from_millis(ms))),
    }
}

/// The first variable that parses, as the SDK skips one that does not.
fn env_parsed<T: FromStr>(env_keys: &[&'static str]) -> Option<(&'static str, T)> {
    env_keys
        .iter()
        .find_map(|&key| Some((key, env::var(key).ok()?.parse().ok()?)))
}

fn otlp_metrics(temporality: Temporality) -> Result<MetricExporter, InitError> {
    let otlp = Otlp::new(Signal::Metrics);
    let builder = MetricExporter::builder().with_temporality(temporality);
    Ok(match env_transport(otlp.signal) {
        Transport::Grpc => otlp.grpc(builder.with_tonic())?.build()?,
        Transport::Http => otlp.http(builder.with_http())?.build()?,
    })
}

fn otlp_logs() -> Result<LogExporter, InitError> {
    let otlp = Otlp::new(Signal::Logs);
    let builder = LogExporter::builder();
    Ok(match env_transport(otlp.signal) {
        Transport::Grpc => otlp.grpc(builder.with_tonic())?.build()?,
        Transport::Http => otlp.http(builder.with_http())?.build()?,
    })
}

impl Otlp {
    /// The SDK reads the signal's header variable instead of the generic
    /// one, so the generic one is passed in code to merge them.
    fn new(signal: Signal) -> Self {
        let [own, generic] = signal.env(OtlpVar::Headers);
        let generic = is_set(own).then(|| env::var(generic).ok()).flatten();
        Self {
            signal,
            headers: generic
                .as_deref()
                .into_iter()
                .flat_map(parse_headers)
                .collect(),
        }
    }

    /// The SDK drops an invalid HTTP header without a word, so headers are
    /// checked as strictly as gRPC metadata is.
    fn http<B: WithHttpConfig>(self, builder: B) -> Result<B, InitError> {
        HeaderMap::<HeaderValue>::try_from(&self.headers)?;
        Ok(builder.with_headers(self.headers))
    }

    /// The SDK's default TLS config trusts no roots at all, so an `https://`
    /// collector would fail every handshake without the OS store. Metadata is
    /// percent-decoded here, as the HTTP exporter does with headers.
    fn grpc<B: WithTonicConfig>(self, builder: B) -> Result<B, InitError> {
        let roots = self
            .may_use_tls()
            .then(|| ClientTlsConfig::new().with_enabled_roots());
        let metadata: HashMap<_, _> = self
            .headers
            .iter()
            .map(|(key, value)| (key.clone(), percent_decoded(value)))
            .collect();
        Ok(builder
            .set(roots, B::with_tls_config)
            .with_metadata(MetadataMap::from_headers(HeaderMap::try_from(&metadata)?)))
    }

    /// tonic loads the OS trust store as soon as it gets a TLS config, for any
    /// scheme, fails without one, and refuses one for a `unix:` socket. So
    /// roots only go to the endpoint the SDK will reach over TLS, resolved as
    /// the SDK does. The SDK's default endpoint is plain `http://`.
    fn may_use_tls(&self) -> bool {
        env_value(self.signal.env(OtlpVar::Endpoint), |value| {
            !value.is_empty()
        })
        .is_some_and(|endpoint| {
            let insecure = env_value(self.signal.env(OtlpVar::Insecure), |_| true)
                .is_some_and(|value| value.eq_ignore_ascii_case(INSECURE_TRUE));
            reached_over_tls(&endpoint, insecure)
        })
    }
}

/// The SDK keeps an explicit scheme and gives a bare `host:port` `https://`,
/// or `http://` when the insecure flag is set.
fn reached_over_tls(endpoint: &str, insecure: bool) -> bool {
    match endpoint.split_once(SCHEME_SEPARATOR) {
        Some((scheme, _)) if !scheme.contains(['/', '?', '#']) => {
            scheme.eq_ignore_ascii_case(TLS_SCHEME)
        }
        _ => !insecure,
    }
}

/// `key=value` pairs as the SDK splits them, values still percent-encoded.
fn parse_headers(raw: &str) -> impl Iterator<Item = (String, String)> {
    raw.split_terminator(HEADER_SEPARATOR).filter_map(|pair| {
        let (key, value) = pair.split_once(HEADER_KEY_VALUE)?;
        let (key, value) = (key.trim(), value.trim());
        (!key.is_empty() && !value.is_empty()).then(|| (key.to_string(), value.to_string()))
    })
}

/// An invalid escape stays as written.
fn percent_decoded(value: &str) -> String {
    percent_decode_str(value)
        .decode_utf8()
        .map_or_else(|_| value.to_string(), Cow::into_owned)
}

/// Set to anything but blanks, as the SDK reads its variables.
fn is_set(key: &str) -> bool {
    env::var(key).is_ok_and(|value| !value.trim().is_empty())
}

/// The SDK picks the transport from the environment only when it builds the
/// exporter itself. A gRPC exporter built that way has no tokio runtime and
/// panics, and it gets no TLS roots. So maki looks for gRPC up front, skipping
/// unknown values as the SDK does, and leaves the HTTP flavour to the SDK.
fn env_transport(signal: Signal) -> Transport {
    let grpc = env_value(signal.env(OtlpVar::Protocol), |value| {
        PROTOCOLS
            .iter()
            .any(|protocol| value.eq_ignore_ascii_case(protocol))
    })
    .is_some_and(|value| value.eq_ignore_ascii_case(OTEL_EXPORTER_OTLP_PROTOCOL_GRPC));
    if grpc {
        Transport::Grpc
    } else {
        Transport::Http
    }
}

/// The first variable whose value the SDK would accept.
fn env_value(keys: [&str; 2], accept: impl Fn(&str) -> bool) -> Option<String> {
    keys.into_iter()
        .find_map(|key| env::var(key).ok().filter(|value| accept(value)))
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;
    use crate::settings::{ENV_ENABLE, ENV_LOGS_EXPORTER, ENV_METRICS_EXPORTER};

    const OTLP: &str = "otlp";
    const CONSOLE: &str = "console";
    const GRPC: &str = "grpc";
    const HTTP_PROTOBUF: &str = "http/protobuf";
    /// Read by maki and by the OpenTelemetry SDK.
    const ENV_PREFIXES: [&str; 2] = ["OTEL_", "MAKI_"];

    fn set_env(vars: &[(&str, &str)]) {
        isolate_env();
        for (key, value) in vars {
            unsafe { env::set_var(key, value) };
        }
    }

    #[test_case(&[], Transport::Http; "http_by_default")]
    #[test_case(&[(OTEL_EXPORTER_OTLP_PROTOCOL, "GRPC")], Transport::Grpc; "generic_variable_in_any_case")]
    #[test_case(&[(OTEL_EXPORTER_OTLP_PROTOCOL, GRPC), (OTEL_EXPORTER_OTLP_METRICS_PROTOCOL, HTTP_PROTOBUF)], Transport::Http; "signal_variable_first")]
    #[test_case(&[(OTEL_EXPORTER_OTLP_PROTOCOL, GRPC), (OTEL_EXPORTER_OTLP_METRICS_PROTOCOL, "udp")], Transport::Grpc; "unknown_value_is_skipped")]
    fn metrics_transport(vars: &[(&str, &str)], expected: Transport) {
        set_env(vars);
        assert_eq!(env_transport(Signal::Metrics), expected);
    }

    /// The SDK reads either header variable, never both.
    #[test_case(Signal::Metrics, &[("authorization", "Bearer%20x")]; "merged_under_the_signal_variable")]
    #[test_case(Signal::Logs, &[]; "left_to_the_sdk")]
    fn generic_header_variable(signal: Signal, expected: &[(&str, &str)]) {
        set_env(&[
            (OTEL_EXPORTER_OTLP_HEADERS, "authorization=Bearer%20x"),
            (OTEL_EXPORTER_OTLP_METRICS_HEADERS, "x-team=core"),
        ]);
        let expected: HashMap<_, _> = expected
            .iter()
            .map(|&(key, value)| (key.to_string(), value.to_string()))
            .collect();
        assert_eq!(Otlp::new(signal).headers, expected);
    }

    #[test_case("a=1, b = 2 ,=3,c=,d", &[("a", "1"), ("b", "2")]; "skips_what_the_sdk_skips")]
    #[test_case("", &[]; "empty")]
    fn parses_headers_like_the_sdk(raw: &str, expected: &[(&str, &str)]) {
        let expected: Vec<_> = expected
            .iter()
            .map(|&(key, value)| (key.to_string(), value.to_string()))
            .collect();
        assert_eq!(parse_headers(raw).collect::<Vec<_>>(), expected);
    }

    #[test_case("Bearer%20x", "Bearer x"; "escape")]
    #[test_case("100%", "100%"; "invalid_escape_stays")]
    #[test_case("plain", "plain"; "plain")]
    fn percent_decodes_metadata(raw: &str, expected: &str) {
        assert_eq!(percent_decoded(raw), expected);
    }

    #[test_case(None, Temporality::Delta; "delta_by_default")]
    #[test_case(Some("Cumulative"), Temporality::Cumulative; "variable")]
    #[test_case(Some("sometimes"), Temporality::Delta; "invalid_variable_falls_back")]
    fn temporality_is(env: Option<&str>, expected: Temporality) {
        set_env(&[]);
        if let Some(env) = env {
            unsafe { env::set_var(OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE, env) };
        }
        assert_eq!(temporality(), expected);
    }

    #[test_case(&[(OTEL_BLRP_SCHEDULE_DELAY, "500")], Ok(Some(500)); "standard_variable")]
    #[test_case(&[(ENV_LOGS_EXPORT_INTERVAL, "250"), (OTEL_BLRP_SCHEDULE_DELAY, "500")], Ok(Some(250)); "claude_code_variable_first")]
    #[test_case(&[(ENV_LOGS_EXPORT_INTERVAL, "0")], Err(ENV_LOGS_EXPORT_INTERVAL); "zero_is_rejected")]
    fn logs_interval(vars: &[(&str, &str)], expected: Result<Option<u64>, &str>) {
        set_env(vars);
        let result = interval(&[ENV_LOGS_EXPORT_INTERVAL, OTEL_BLRP_SCHEDULE_DELAY]);
        assert_eq!(
            result.map(|delay| delay.map(|delay| delay.as_millis() as u64)),
            expected.map_err(|key| InvalidSetting::new(key, "0", EXPECTED_INTERVAL))
        );
    }

    #[test_case("http://collector:4317", false, false; "http")]
    #[test_case("unix:///run/otel.sock", false, false; "unix_socket")]
    #[test_case("https://collector:4317", false, true; "https")]
    #[test_case("HTTPS://collector:4317", false, true; "https_uppercase")]
    #[test_case("https://collector:4317", true, true; "https_wins_over_insecure")]
    #[test_case("collector:4317", false, true; "schemeless")]
    #[test_case("collector:4317", true, false; "schemeless_insecure")]
    #[test_case("collector:4317/a://b", true, false; "separator_after_a_path")]
    fn grpc_roots_only_where_the_sdk_uses_tls(endpoint: &str, insecure: bool, expected: bool) {
        assert_eq!(reached_over_tls(endpoint, insecure), expected);
    }

    #[test]
    fn rejects_an_invalid_http_header() {
        set_env(&[
            (OTEL_EXPORTER_OTLP_HEADERS, "authorization=Bearer a\nb"),
            (OTEL_EXPORTER_OTLP_METRICS_HEADERS, "x-team=core"),
        ]);
        assert!(matches!(
            Otlp::new(Signal::Metrics).http(MetricExporter::builder().with_http()),
            Err(InitError::Headers(_))
        ));
    }

    #[test]
    fn rejects_a_queue_the_sdk_cannot_allocate() {
        let size = (MAX_LOGS_QUEUE_SIZE + 1).to_string();
        set_env(&[(OTEL_BLRP_MAX_QUEUE_SIZE, &size)]);
        assert_eq!(
            batch_config().err().unwrap(),
            InvalidSetting::new(OTEL_BLRP_MAX_QUEUE_SIZE, &size, EXPECTED_QUEUE_SIZE)
        );
    }

    #[test]
    fn rejects_a_zero_metrics_interval() {
        set_env(&[(OTEL_METRIC_EXPORT_INTERVAL, "0")]);
        let result = meter_provider(&[Exporter::Console], Resource::builder().build());
        assert!(matches!(
            result,
            Err(InitError::Settings(err))
                if err == InvalidSetting::new(OTEL_METRIC_EXPORT_INTERVAL, "0", EXPECTED_INTERVAL)
        ));
    }

    /// The SDK and `batch_config` read the developer's shell, so its
    /// telemetry variables go first. Sound because nextest runs each test in
    /// its own process, before any other thread starts.
    fn isolate_env() {
        for (key, _) in env::vars_os() {
            if key
                .to_str()
                .is_some_and(|key| ENV_PREFIXES.iter().any(|prefix| key.starts_with(prefix)))
            {
                unsafe { env::remove_var(key) };
            }
        }
    }

    /// gRPC panics at build time without a tokio runtime, and only a live
    /// collector would notice otherwise.
    #[test_case(OTLP, GRPC, "http://127.0.0.1:9"; "grpc")]
    #[test_case(OTLP, GRPC, "https://127.0.0.1:9"; "grpc_tls")]
    #[test_case(OTLP, GRPC, "unix:///tmp/maki-otel.sock"; "grpc_unix_socket")]
    #[test_case(OTLP, HTTP_PROTOBUF, "https://127.0.0.1:9"; "http_tls")]
    #[test_case(CONSOLE, GRPC, ""; "console")]
    #[tokio::test]
    async fn providers_build_for_every_exporter(exporter: &str, protocol: &str, endpoint: &str) {
        set_env(&[
            (ENV_ENABLE, "1"),
            (ENV_METRICS_EXPORTER, exporter),
            (ENV_LOGS_EXPORTER, exporter),
            (OTEL_EXPORTER_OTLP_PROTOCOL, protocol),
            (OTEL_EXPORTER_OTLP_ENDPOINT, endpoint),
        ]);
        let settings = crate::settings::resolve(|key| env::var(key).ok())
            .expect("settings should resolve")
            .expect("telemetry should be enabled");

        let (metrics, logs) = providers(&settings).expect("providers should build");

        metrics
            .expect("metrics provider")
            .shutdown()
            .expect("metrics shutdown");
        logs.expect("logs provider")
            .shutdown()
            .expect("logs shutdown");
    }
}
