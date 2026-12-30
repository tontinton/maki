#![cfg_attr(test, allow(clippy::disallowed_methods))]
// They panic once nobody reads. Use those of `maki_storage`.
#![warn(clippy::print_stdout, clippy::print_stderr)]

pub mod browser;
mod child_env;
pub(crate) mod error;
pub mod headers;
pub mod http;
pub(crate) mod image;
pub(crate) mod manifest;
pub mod model;
pub mod model_registry;
pub mod models_cache;
pub mod pricing;
pub mod provider;
pub(crate) mod providers;
pub mod retry;
pub mod spec;
/// Tests only, here and in other crates. Always built because a cargo feature
/// gating it would pass in the workspace build and fail a lone crate.
pub mod test_support;
#[cfg(webpki_store)]
mod tls;
pub mod tokens;
pub(crate) mod types;

pub use browser::open_url;
pub use child_env::{shell_command, strip_provider_keys};
pub use error::{AgentError, Overflow};
pub use maki_storage::sessions::{LOG_FORMAT_VERSION, add_cost};
pub use model::{
    FactSource, FactSources, FastPricing, Model, ModelEntry, ModelError, ModelFamily, ModelInfo,
    ModelPricing, ModelTier, ThinkingOption, ThinkingSupport, TokenUsage, format_elapsed,
    format_tokens,
};
pub use pricing::{model_cost, settle_session};
pub use providers::catalog::ProviderData;
pub use providers::catalog::{
    catalog_provider, catalog_provider_if_available, catalog_providers,
    catalog_providers_if_available, refresh_catalog, warm_catalog,
};
pub use providers::copilot::auth as copilot_auth;
pub use providers::custom;
pub use providers::openai::auth as openai_auth;
pub use providers::plugin;
pub use providers::xai::auth as xai_auth;
pub use providers::{KeyHeader, KeyPool, KeyRotation, ResolvedAuth};
pub use providers::{Timeouts, user_agent};
pub use providers::{client_builder, with_system_trust};
pub use tokens::{
    ContextGauge, estimate_message_tokens, estimate_prompt_tokens, prompt_observation,
};
pub use types::{
    CONTEXT_UPDATE_WITHOUT_FACTS, CompactionMark, ContentBlock, DEFER_LOADING_KEY,
    EMPTY_RESPONSE_MARKER, Effort, EffortDialect, FACTS_WITHOUT_CONTEXT_UPDATE, IMAGE_EVICTED_NOTE,
    IMAGE_OMITTED_NOTE, IMAGE_PLACEHOLDER, IMAGE_UNUSABLE_NOTE, ImageMediaType, ImageSource,
    InputTransformation, Message, MessageKind, ModelUsageRow, ProviderEvent, ProviderUsage,
    RequestOptions, Role, StopReason, StreamResponse, THINKING_USAGE, TaskAnswer, TaskEnd,
    TaskSettled, ThinkingConfig, ThinkingFallback, UNKNOWN_IMAGE_MEDIA_TYPE, UNTYPED_BLOCK,
    UsageLimit, accept_sent_images, adapt_images_for_model, dialect, forgive_refused_images,
    is_deferred_tool, non_empty_tool_result, refuse_sent_images,
};
