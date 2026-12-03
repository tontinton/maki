//! The OTLP resource: who is reporting, on what machine. The SDK's detectors
//! read `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES`.

use std::env::consts;

use opentelemetry::{InstrumentationScope, Key, KeyValue};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::resource::{ResourceDetector, SdkProvidedResourceDetector};

use crate::export::Set;

pub const SCOPE_NAME: &str = "maki";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_SERVICE_NAME: &str = "maki";

const KEY_SERVICE_NAME: &str = "service.name";
const KEY_SERVICE_VERSION: &str = "service.version";
const KEY_OS_TYPE: &str = "os.type";
const KEY_HOST_ARCH: &str = "host.arch";
/// What the SDK calls a service nobody named, optionally followed by
/// `:<executable>`.
const UNKNOWN_SERVICE: &str = "unknown_service";

pub fn build() -> Resource {
    let env_name = service_name(&SdkProvidedResourceDetector.detect());
    Resource::builder()
        .with_attributes([
            KeyValue::new(KEY_SERVICE_VERSION, VERSION),
            KeyValue::new(KEY_OS_TYPE, consts::OS),
            KeyValue::new(KEY_HOST_ARCH, consts::ARCH),
        ])
        .with_attributes(
            env_name
                .is_none()
                .then(|| KeyValue::new(KEY_SERVICE_NAME, DEFAULT_SERVICE_NAME)),
        )
        .set(env_name, |builder, name| builder.with_service_name(name))
        .build()
}

/// The name from `OTEL_SERVICE_NAME` or a `service.name` in
/// `OTEL_RESOURCE_ATTRIBUTES`, unless the SDK fell back to its own.
fn service_name(detected: &Resource) -> Option<String> {
    detected
        .get(&Key::from_static_str(KEY_SERVICE_NAME))
        .map(|name| name.as_str().into_owned())
        .filter(|name| !name.starts_with(UNKNOWN_SERVICE))
}

pub(crate) fn scope() -> InstrumentationScope {
    InstrumentationScope::builder(SCOPE_NAME)
        .with_version(VERSION)
        .build()
}

#[cfg(test)]
mod tests {
    use std::env;

    use opentelemetry::Value;
    use test_case::test_case;

    use super::*;

    const ENV_SERVICE_NAME: &str = "OTEL_SERVICE_NAME";
    const ENV_RESOURCE_ATTRIBUTES: &str = "OTEL_RESOURCE_ATTRIBUTES";
    const ENV_NAME: &str = "billing";

    fn value(resource: &Resource, key: &'static str) -> Option<Value> {
        resource.get(&Key::from_static_str(key))
    }

    #[test_case("unknown_service:maki", None; "sdk_fallback_with_executable")]
    #[test_case("unknown_service", None; "sdk_fallback")]
    #[test_case(ENV_NAME, Some(ENV_NAME); "named_in_the_environment")]
    fn takes_only_a_service_the_environment_names(detected: &str, expected: Option<&str>) {
        let resource = Resource::builder_empty()
            .with_service_name(detected.to_string())
            .build();
        assert_eq!(service_name(&resource).as_deref(), expected);
    }

    #[test_case(&[(ENV_SERVICE_NAME, ENV_NAME)], ENV_NAME; "service_name")]
    #[test_case(&[(ENV_RESOURCE_ATTRIBUTES, "service.name=billing")], ENV_NAME; "resource_attributes")]
    #[test_case(&[(ENV_SERVICE_NAME, ENV_NAME), (ENV_RESOURCE_ATTRIBUTES, "service.name=other")], ENV_NAME; "service_name_beats_resource_attributes")]
    #[test_case(&[], DEFAULT_SERVICE_NAME; "maki_when_nothing_names_it")]
    fn service_is_named_by(vars: &[(&str, &str)], expected: &'static str) {
        // Sound because nextest runs each test in its own process.
        unsafe {
            env::remove_var(ENV_SERVICE_NAME);
            env::remove_var(ENV_RESOURCE_ATTRIBUTES);
            for (key, raw) in vars {
                env::set_var(key, raw);
            }
        }
        let resource = build();
        assert_eq!(value(&resource, KEY_SERVICE_NAME), Some(expected.into()));
        assert_eq!(value(&resource, KEY_SERVICE_VERSION), Some(VERSION.into()));
    }
}
