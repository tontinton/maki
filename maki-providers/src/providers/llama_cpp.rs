use std::sync::{Arc, Mutex};

use maki_config::providers::Protocol;

use crate::AgentError;
use crate::model::ModelFamily;
use crate::provider::Provider;
use crate::providers::aperture::DEFAULT_PATH_PREFIX;
use crate::spec::{
    ApertureRoute, AuthDoc, Build, CatalogDoc, GeneratedDocs, LoginConfig, NO_CURATED_MODELS,
    Native, ProviderSpec,
};

use super::local::{LLAMACPP, LocalEndpoint};
use super::{ResolvedAuth, Timeouts};

const FEATURES: &str =
    "Local or remote inference via LLAMA_CPP_HOST, set optional key via LLAMA_CPP_API_KEY";

const DISCOVERY_NOTE: &str = "Connects to any OpenAI-compatible `/v1` endpoint. Set `LLAMA_CPP_HOST` \
     to your server address (e.g. `http://localhost:8080`). There is no default.";

pub(crate) const SPEC: ProviderSpec = ProviderSpec {
    slug: LLAMACPP.slug,
    display_name: LLAMACPP.display_name,
    api_key_env: LLAMACPP.api_key_env,
    family: ModelFamily::Generic,
    supports_thinking: true,
    supports_deferred_tools: false,
    supports_fast: false,
    fast_exclude_prefixes: &[],
    sends_thinking: |model, choice| LLAMACPP.sends_thinking(model, choice),
    thinking_fields_fallback: |_| LLAMACPP.fields_fallback(),
    accepts_arbitrary_models: true,
    catalog_is_authoritative: false,
    fallback_max_output: None,
    fallback_context_window: 128_000,
    models_toml: NO_CURATED_MODELS,
    pricing_schedule: None,
    build: Build::Native(Native {
        new: create,
        with_auth: create_with_auth,
    }),
    aperture: Some(ApertureRoute {
        path_prefix: DEFAULT_PATH_PREFIX,
    }),
    login: Some(LoginConfig {
        protocol: Protocol::Openai,
        default_base_url: LLAMACPP.default_host,
        default_model: Some(LLAMACPP.default_model),
        plans: None,
        login_url: None,
        needs_url: true,
    }),
    docs: GeneratedDocs {
        // Docs quote the codec url, which carries the `/v1` segment the login
        // default leaves off.
        api_urls: &[super::local::LLAMACPP_BASE_URL],
        features: Some(FEATURES),
        auth: AuthDoc::EnvVar,
        catalog: CatalogDoc::Discovered(DISCOVERY_NOTE),
        trailing_notes: &[],
    },
};

inventory::submit!(SPEC.config_row());

fn create(timeouts: Timeouts) -> Result<Box<dyn Provider>, AgentError> {
    Ok(Box::new(LocalEndpoint::new(&LLAMACPP, timeouts)?))
}

fn create_with_auth(
    auth: Arc<Mutex<ResolvedAuth>>,
    timeouts: Timeouts,
    system_prefix: Option<String>,
) -> Box<dyn Provider> {
    Box::new(LocalEndpoint::with_auth(&LLAMACPP, auth, timeouts).with_system_prefix(system_prefix))
}
