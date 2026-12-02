//! Anthropic allows 4 cache breakpoints per request. We place them on: the last tool
//! definition, the system prompt, and the last block of the 2 most recent messages.

pub(crate) mod bedrock;
pub(crate) mod shared;

use std::str::from_utf8;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::TryStreamExt;
use maki_storage::blocking;
use maki_storage::id::SessionRef;
use reqwest::header::HeaderValue;
use reqwest::{Client, Method, Request, RequestBuilder};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};
use url::Url;

use maki_config::providers::Protocol;
use maki_config::providers::ThinkingDisplay;

use crate::headers::header_value;
use crate::model::{Model, ModelFamily};
use crate::provider::{BoxFuture, Provider};
use crate::providers::aperture::NO_PATH_PREFIX;
use crate::spec::{
    ApertureRoute, AuthDoc, Build, CatalogDoc, GeneratedDocs, LoginConfig, Native, ProviderSpec,
    sends_as_chosen,
};
use crate::{
    AgentError, Message, ProviderEvent, ProviderUsage, RequestOptions, StreamResponse, UsageLimit,
};

use super::codec::SessionCarrier;
use super::{KeyHeader, KeyPool, KeyRotation, ResolvedAuth, SseBody, Timeouts};

pub(crate) const API_VERSION: &str = "2023-06-01";
const API_ORIGIN: &str = "https://api.anthropic.com";
const API_HOST: &str = "api.anthropic.com";
const MESSAGES_PATH: &str = "/v1/messages";
const MODELS_PATH: &str = "/v1/models?limit=1000";
const USAGE_PATH: &str = "/api/oauth/usage";
const FAST_MODE_BETA: &str = "fast-mode-2026-02-01";
const OAUTH_BETA: &str = "oauth-2025-04-20";
const BLOCK_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
const DISPLAY_UPDATES_BETA: &str = "thinking-display-updates-2026-08-18";
const DISPLAY_UPDATES: &str = "updates";
const DISPLAY_REJECTED_HINT: &str = "thinking.display";
const BETA_HEADER: &str = "anthropic-beta";
const BETA_SEPARATOR: &str = ",";
const MONEY_EXPONENT: u32 = 2;
const LABEL_SESSION: &str = "Current session";
const LABEL_WEEK_ALL: &str = "Current week (all models)";

pub(crate) const SLUG: &str = "anthropic";
pub(crate) const DISPLAY_NAME: &str = "Anthropic";
const ENV_VAR: &str = "ANTHROPIC_API_KEY";
pub(crate) const API_KEY_HEADER: &str = "x-api-key";
const DEFAULT_MODEL: &str = "anthropic/claude-sonnet-4-6";
const LOGIN_URL: &str = "https://console.anthropic.com/settings/keys";
/// The messages endpoint, which is what the docs quote; the provider itself
/// builds it from [`API_ORIGIN`] plus [`MESSAGES_PATH`].
const DOC_API_URL: &str = "https://api.anthropic.com/v1/messages";
const FEATURES: &str = "Prompt caching, thinking mode (adaptive/budgeted), advanced tool use";

const LONG_CONTEXT_NOTE: &str = r#"Add `-1m` to any Claude model, like `claude-sonnet-4-6-1m`, to use the 1M token context window."#;

const BEDROCK_NOTE: &str = r#"#### Amazon Bedrock

If you already use Claude through AWS Bedrock, you can point Maki at it instead of the direct Anthropic API. Set `CLAUDE_CODE_USE_BEDROCK=1` and Maki will route all Anthropic requests through Bedrock. The same models, the same features, just a different door.

The region comes from `AWS_REGION`, then `AWS_DEFAULT_REGION`, then your AWS profile, and falls back to `us-east-1`. Auth uses the first of these that is set:

| Method | Env vars |
|--------|----------|
| Bearer token | `AWS_BEARER_TOKEN_BEDROCK` |
| Gateway proxy | `CLAUDE_CODE_SKIP_BEDROCK_AUTH=1` + `ANTHROPIC_BEDROCK_BASE_URL` (skips signing, useful behind a proxy that handles auth) |
| AWS credentials | The AWS SDK's default chain: `AWS_ACCESS_KEY_ID` + `AWS_SECRET_ACCESS_KEY`, `AWS_PROFILE` (static keys, SSO, `credential_process`, assumed roles, `aws login`), web identity, container and instance credentials |

Temporary AWS credentials are refreshed 5 minutes before they expire. After `aws sso login`, the next request picks up the new session.

You can override the model with `ANTHROPIC_MODEL` and the endpoint with `ANTHROPIC_BEDROCK_BASE_URL`. These env var names match Claude Code, so if you were already using Bedrock there, the same setup works here."#;

pub(crate) const SPEC: ProviderSpec = ProviderSpec {
    slug: SLUG,
    display_name: DISPLAY_NAME,
    api_key_env: ENV_VAR,
    family: ModelFamily::Claude,
    supports_thinking: true,
    supports_deferred_tools: true,
    sends_thinking: sends_as_chosen,
    thinking_fields_fallback: |_| None,
    accepts_arbitrary_models: false,
    catalog_is_authoritative: false,
    fallback_max_output: Some(128_000),
    fallback_context_window: 200_000,
    models_toml: include_str!("../../../models/anthropic.toml"),
    pricing_schedule: None,
    build: Build::Native(Native {
        new: create,
        with_auth: create_with_auth,
    }),
    aperture: Some(ApertureRoute {
        path_prefix: NO_PATH_PREFIX,
    }),
    login: Some(LoginConfig {
        protocol: Protocol::Anthropic,
        default_base_url: API_ORIGIN,
        default_model: DEFAULT_MODEL,
        plans: None,
        login_url: Some(LOGIN_URL),
        needs_url: false,
    }),
    docs: GeneratedDocs {
        api_urls: &[DOC_API_URL],
        features: Some(FEATURES),
        auth: AuthDoc::EnvVar,
        catalog: CatalogDoc::Table,
        trailing_notes: &[LONG_CONTEXT_NOTE, BEDROCK_NOTE],
    },
};

inventory::submit!(SPEC.config_row());

fn is_display_rejected(error: &AgentError) -> bool {
    matches!(error, AgentError::Api { status: 400 | 422, message, .. } if message.contains(DISPLAY_REJECTED_HINT))
}

fn create(timeouts: Timeouts) -> Result<Box<dyn Provider>, AgentError> {
    if bedrock::is_enabled() {
        Ok(Box::new(bedrock::Bedrock::new(timeouts)))
    } else {
        Ok(Box::new(Anthropic::new(timeouts)?))
    }
}

fn create_with_auth(
    auth: Arc<Mutex<ResolvedAuth>>,
    timeouts: Timeouts,
    system_prefix: Option<String>,
) -> Box<dyn Provider> {
    Box::new(Anthropic::with_auth(auth, timeouts).with_system_prefix(system_prefix))
}

/// Returns whether the fast-mode beta header must be attached. We re-check
/// `supports_fast()` here rather than trusting `opts.fast` alone, so a stale UI
/// flag can never bill an ineligible model at the premium fast-mode rate.
fn apply_fast_mode(body: &mut Value, model: &Model, opts: RequestOptions) -> bool {
    let on = opts.fast && model.supports_fast();
    if on {
        body["speed"] = json!("fast");
    }
    on
}

/// The beta header alone makes the API list thinking blocks that fail the
/// prefix check in `input_transformations` without changing what the model
/// reads, so a moved prefix shows up in the logs. Setting
/// `prefix_mismatch_behavior` instead would opt an older account into
/// enforcement and drop reasoning it still reads. Where the check is enforced
/// the request fails, see [`crate::AgentError::is_thinking_unbound`]. Only
/// the Anthropic API itself gets it, because a gateway may reject the header.
fn reports_block_binding(body: &Value, anthropic_api: bool) -> bool {
    anthropic_api && body.get("thinking").is_some()
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct OauthUsage {
    limits: Vec<ApiLimit>,
    spend: Option<Spend>,
    five_hour: Option<UsageWindow>,
    seven_day: Option<UsageWindow>,
    seven_day_sonnet: Option<UsageWindow>,
    seven_day_opus: Option<UsageWindow>,
    extra_usage: Option<ExtraUsage>,
}

#[derive(Deserialize)]
struct ApiLimit {
    kind: String,
    #[serde(default)]
    percent: Option<f64>,
    #[serde(default)]
    resets_at: Option<String>,
    #[serde(default)]
    scope: Value,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Spend {
    enabled: bool,
    percent: Option<f64>,
    used: Option<Money>,
}

#[derive(Deserialize)]
struct Money {
    amount_minor: i64,
    #[serde(default)]
    currency: Option<String>,
    #[serde(default)]
    exponent: Option<u32>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct UsageWindow {
    utilization: Option<f64>,
    resets_at: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ExtraUsage {
    is_enabled: bool,
    utilization: Option<f64>,
    used_credits: Option<f64>,
    currency: Option<String>,
    decimal_places: Option<u32>,
}

fn parse_reset(rfc3339: &str) -> Option<u64> {
    let ts: jiff::Timestamp = rfc3339.parse().ok()?;
    u64::try_from(ts.as_millisecond()).ok()
}

fn spent(minor_units: f64, exponent: Option<u32>, currency: Option<&str>) -> String {
    let amount = minor_units / 10f64.powi(exponent.unwrap_or(MONEY_EXPONENT) as i32);
    match currency {
        None | Some("USD") => format!("${amount:.2} spent"),
        Some(c) => format!("{amount:.2} {c} spent"),
    }
}

fn limit_label(l: &ApiLimit) -> String {
    match l.kind.as_str() {
        "session" => LABEL_SESSION.into(),
        "weekly_all" => LABEL_WEEK_ALL.into(),
        "weekly_scoped" => match l
            .scope
            .pointer("/model/display_name")
            .and_then(Value::as_str)
        {
            Some(name) => format!("Current week ({name})"),
            None => "Current week".into(),
        },
        other => other.into(),
    }
}

fn credits_limit(u: &OauthUsage) -> Option<UsageLimit> {
    let (percent, detail) = match (&u.spend, &u.extra_usage) {
        (Some(s), _) if s.enabled => (
            s.percent.unwrap_or_default(),
            s.used
                .as_ref()
                .map(|m| spent(m.amount_minor as f64, m.exponent, m.currency.as_deref())),
        ),
        (None, Some(e)) if e.is_enabled => (
            e.utilization?,
            e.used_credits
                .map(|c| spent(c, e.decimal_places, e.currency.as_deref())),
        ),
        _ => return None,
    };
    Some(UsageLimit {
        label: "Usage credits".into(),
        percentage: Some(percent.round() as u32),
        reset_at: None,
        detail,
    })
}

impl From<OauthUsage> for ProviderUsage {
    fn from(u: OauthUsage) -> Self {
        let mut limits: Vec<UsageLimit> = u
            .limits
            .iter()
            .filter_map(|l| {
                Some(UsageLimit {
                    label: limit_label(l),
                    percentage: Some(l.percent?.round() as u32),
                    reset_at: l.resets_at.as_deref().and_then(parse_reset),
                    detail: None,
                })
            })
            .collect();
        if limits.is_empty() {
            let windows = [
                (LABEL_SESSION, &u.five_hour),
                (LABEL_WEEK_ALL, &u.seven_day),
                ("Current week (Sonnet)", &u.seven_day_sonnet),
                ("Current week (Opus)", &u.seven_day_opus),
            ];
            limits.extend(windows.into_iter().filter_map(|(label, w)| {
                let w = w.as_ref()?;
                Some(UsageLimit {
                    label: label.into(),
                    percentage: Some(w.utilization?.round() as u32),
                    reset_at: w.resets_at.as_deref().and_then(parse_reset),
                    detail: None,
                })
            }));
        }
        limits.extend(credits_limit(&u));
        ProviderUsage {
            plan: None,
            limits,
            by_model_today: vec![],
        }
    }
}

/// Reduce a `base_url` to a bare origin, tolerating a trailing `/v1/messages`
/// (which Anthropic base URLs historically included) and any query string
/// (e.g. `?beta=true` from Claude Code style endpoints).
fn origin(base_url: &str) -> &str {
    let without_query = base_url.split(['?', '#']).next().unwrap_or(base_url);
    let trimmed = without_query.trim_end_matches('/');
    trimmed.strip_suffix(MESSAGES_PATH).unwrap_or(trimmed)
}

/// True when `base_url` targets the real Anthropic API, directly or via the
/// construction-time base-URL override (so quota stays visible behind a proxy).
fn first_party(base_url: &str, configured_override: Option<&str>) -> bool {
    is_anthropic_api(base_url)
        || configured_override.is_some_and(|configured| origin(configured) == origin(base_url))
}

/// True only for the Anthropic API itself, not a proxy configured in front of
/// it. Compares the parsed host, so a gateway whose URL merely mentions the
/// API host does not pass.
fn is_anthropic_api(base_url: &str) -> bool {
    Url::parse(base_url).is_ok_and(|url| url.host_str() == Some(API_HOST))
}

/// Subscription quota only exists for OAuth tokens against the real Anthropic
/// API; API keys and anthropic-protocol third-party endpoints have none.
/// [`ResolvedAuth::finish`], except that `anthropic-beta` is a list: the betas
/// the credentials or `[<slug>.headers]` name join the ones this request needs
/// (fast mode, 1M context, deferred tools...) instead of replacing them.
fn finish(
    auth: &ResolvedAuth,
    builder: RequestBuilder,
    betas: &[&str],
) -> Result<Request, AgentError> {
    let mut request = auth.finish(builder)?;
    let merged = merge_betas(betas, request.headers().get(BETA_HEADER));
    if !merged.is_empty() {
        let value = header_value(BETA_HEADER, &merged)?;
        request.headers_mut().insert(BETA_HEADER, value);
    }
    Ok(request)
}

fn merge_betas(betas: &[&str], configured: Option<&HeaderValue>) -> String {
    let configured = configured
        .and_then(|value| from_utf8(value.as_bytes()).ok())
        .unwrap_or_default();
    let mut merged: Vec<&str> = Vec::new();
    for beta in betas
        .iter()
        .copied()
        .chain(configured.split(BETA_SEPARATOR).map(str::trim))
    {
        if !beta.is_empty() && !merged.contains(&beta) {
            merged.push(beta);
        }
    }
    merged.join(BETA_SEPARATOR)
}

fn usage_eligible(
    auth: &super::ResolvedAuth,
    fallback_base_url: Option<&str>,
    configured_override: Option<&str>,
) -> bool {
    auth.header(super::AUTHORIZATION_HEADER).is_some()
        && auth
            .base_url
            .as_deref()
            .or(fallback_base_url)
            .is_none_or(|url| first_party(url, configured_override))
}

fn resolve_anthropic_base_url() -> Option<String> {
    let config = maki_config::providers::ProvidersConfig::load();
    maki_config::providers::resolve_base_url("anthropic", config.get("anthropic"))
}

fn resolve_auth_from_key(
    key: &str,
    base_url: Option<String>,
) -> Result<super::ResolvedAuth, AgentError> {
    Ok(
        super::ResolvedAuth::new("anthropic", vec![(API_KEY_HEADER.into(), key.to_string())])?
            .with_base_url(base_url),
    )
}

pub struct Anthropic {
    client: Client,
    auth: Arc<Mutex<super::ResolvedAuth>>,
    key_pool: Option<KeyPool>,
    system_prefix: Option<String>,
    session_id: SessionCarrier,
    stream_timeout: Duration,
    /// Env / `providers.toml` / inventory default, resolved once at construction.
    /// Reused by key rotation / reload so they do not re-parse providers.toml.
    resolved_base_url: Option<String>,
    /// Where a codec caller sends requests when its auth carries no origin.
    /// Kept out of the auth cell, because an origin there outranks the user's.
    fallback_base_url: Option<String>,
    /// Set once the endpoint refused `display: "updates"`, so later requests
    /// ask for summaries without failing first, until restart.
    updates_refused: AtomicBool,
}

impl Anthropic {
    pub fn new(timeouts: super::Timeouts) -> Result<Self, AgentError> {
        let pool = KeyPool::resolve("anthropic", ENV_VAR)?;
        let resolved_base_url = resolve_anthropic_base_url();
        let resolved = resolve_auth_from_key(pool.current(), resolved_base_url.clone())?;
        debug!(keys = pool.len(), "using API key authentication");
        Ok(Self {
            client: super::http_client(timeouts),
            auth: Arc::new(Mutex::new(resolved)),
            key_pool: Some(pool),
            system_prefix: None,
            session_id: SessionCarrier::default(),
            stream_timeout: timeouts.stream,
            resolved_base_url,
            fallback_base_url: None,
            updates_refused: AtomicBool::new(false),
        })
    }

    pub(crate) fn with_auth(
        auth: Arc<Mutex<super::ResolvedAuth>>,
        timeouts: super::Timeouts,
    ) -> Self {
        Self {
            client: super::http_client(timeouts),
            auth,
            key_pool: None,
            system_prefix: None,
            session_id: SessionCarrier::default(),
            stream_timeout: timeouts.stream,
            // Custom / dynamic callers own their base URL; treating it as the
            // anthropic override would make every third-party endpoint look
            // first party and poll `/api/oauth/usage` against it.
            resolved_base_url: None,
            fallback_base_url: None,
            updates_refused: AtomicBool::new(false),
        }
    }

    pub(crate) fn with_system_prefix(mut self, prefix: Option<String>) -> Self {
        self.system_prefix = prefix;
        self
    }

    pub(crate) fn with_session_id(mut self, session_id: SessionCarrier) -> Self {
        self.session_id = session_id;
        self
    }

    pub(crate) fn with_fallback_base_url(mut self, base_url: Option<String>) -> Self {
        self.fallback_base_url = base_url;
        self
    }

    /// Where requests go. Everything that asks "is this the real API?" must ask
    /// here, or a plugin's `base_url` (kept in the fallback) reads as Anthropic.
    fn base_url<'a>(&'a self, auth: &'a super::ResolvedAuth) -> &'a str {
        auth.base_url
            .as_deref()
            .or(self.fallback_base_url.as_deref())
            .unwrap_or(API_ORIGIN)
    }

    fn build_request(
        &self,
        method: Method,
        path: &str,
        betas: &[&str],
    ) -> Result<Request, AgentError> {
        let auth = self.auth.lock().unwrap();
        finish(&auth, self.request_with(&auth, method, path), betas)
    }

    /// What maki sends on its own, for [`finish`] to go over.
    fn request_with(&self, auth: &ResolvedAuth, method: Method, path: &str) -> RequestBuilder {
        let url = format!("{}{path}", origin(self.base_url(auth)));
        self.client
            .request(method, url)
            .header("anthropic-version", API_VERSION)
    }

    async fn do_stream_request(
        &self,
        auth: &ResolvedAuth,
        body: &Value,
        event_tx: &UnboundedSender<ProviderEvent>,
        betas: &[&str],
        display: ThinkingDisplay,
    ) -> Result<StreamResponse, AgentError> {
        let json_body = serde_json::to_vec(body)?;
        let request = finish(
            auth,
            self.request_with(auth, Method::POST, MESSAGES_PATH)
                .header("content-type", "application/json")
                .body(json_body),
            betas,
        )?;
        super::ok_sse(&self.client, request, self.stream_timeout, |body| {
            parse_sse(body, event_tx, display)
        })
        .await
    }

    async fn do_list_models(&self) -> Result<Vec<crate::model::ModelInfo>, AgentError> {
        let mut models = Vec::new();
        let mut after_id: Option<String> = None;

        loop {
            let mut path = MODELS_PATH.to_string();
            if let Some(cursor) = &after_id {
                path.push_str(&format!("&after_id={cursor}"));
            }

            let request = self.build_request(Method::GET, &path, &[])?;
            let body_text = super::ok_text(&self.client, request).await?;
            let page: ModelsPage = serde_json::from_str(&body_text)?;
            for m in page.data {
                models.extend(discovered_model_infos(m));
            }

            match page.last_id {
                Some(cursor) if page.has_more && after_id.as_ref() != Some(&cursor) => {
                    after_id = Some(cursor)
                }
                _ => break,
            }
        }

        models.sort_by(|a, b| a.id.cmp(&b.id));
        models.dedup_by(|a, b| a.id == b.id);
        Ok(models)
    }
}

impl Provider for Anthropic {
    fn stream_message<'a>(
        &'a self,
        model: &'a Model,
        messages: &'a [Message],
        system: &'a str,
        tools: &'a Value,
        event_tx: &'a UnboundedSender<ProviderEvent>,
        opts: RequestOptions,
        session_id: Option<&'a SessionRef>,
    ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
        Box::pin(async move {
            let system_blocks = if let Some(prefix) = &self.system_prefix {
                vec![
                    shared::SystemBlock {
                        r#type: "text",
                        text: prefix,
                        cache_control: None,
                    },
                    shared::SystemBlock {
                        r#type: "text",
                        text: system,
                        cache_control: Some(shared::EPHEMERAL),
                    },
                ]
            } else {
                vec![shared::SystemBlock {
                    r#type: "text",
                    text: system,
                    cache_control: Some(shared::EPHEMERAL),
                }]
            };

            let mut auth = self.auth.lock().unwrap().clone();
            let anthropic_api = is_anthropic_api(self.base_url(&auth));
            let requested = if self.updates_refused.load(Ordering::Relaxed) {
                ThinkingDisplay::Summarized
            } else {
                auth.thinking_display
            };
            let mut body = shared::build_request_body_with_system(
                model,
                messages,
                &system_blocks,
                tools,
                opts.thinking,
                requested,
                auth.top_p,
            );
            body["model"] = json!(shared::strip_long_context(&model.id));
            body["stream"] = json!(true);
            let mut betas = Vec::new();
            if apply_fast_mode(&mut body, model, opts) {
                betas.push(FAST_MODE_BETA);
            }
            if model.id.ends_with(shared::LONG_CONTEXT_SUFFIX) {
                betas.push(shared::LONG_CONTEXT_BETA);
            }
            if shared::has_deferred_tools(tools) {
                betas.push(shared::BETA_DEFERRED_TOOLS);
            }
            if reports_block_binding(&body, anthropic_api) {
                betas.push(BLOCK_BINDING_BETA);
            }
            if let Some(session) = session_id {
                self.session_id.apply(session, &mut body, &mut auth)?;
            }

            let updates = body["thinking"]["display"] == DISPLAY_UPDATES;
            let display = if updates {
                betas.push(DISPLAY_UPDATES_BETA);
                ThinkingDisplay::Updates
            } else {
                ThinkingDisplay::Summarized
            };

            debug!(model = %model.id, num_messages = messages.len(), thinking = ?opts.thinking, ?betas, "sending API request");
            match self
                .do_stream_request(&auth, &body, event_tx, &betas, display)
                .await
            {
                Err(error) if updates && is_display_rejected(&error) => {
                    warn!(%error, model = %model.id, "thinking display updates rejected, falling back to summarized");
                    self.updates_refused.store(true, Ordering::Relaxed);
                    body["thinking"]["display"] = json!("summarized");
                    betas.retain(|beta| *beta != DISPLAY_UPDATES_BETA);
                    self.do_stream_request(
                        &auth,
                        &body,
                        event_tx,
                        &betas,
                        ThinkingDisplay::Summarized,
                    )
                    .await
                }
                result => result,
            }
        })
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<crate::model::ModelInfo>, AgentError>> {
        Box::pin(self.do_list_models())
    }

    fn reload_auth(&self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async {
            // Credentials handed in through `with_auth` belong to the caller,
            // and our vendor key must never follow them to a third-party origin.
            if self.key_pool.is_none() {
                return Ok(());
            }
            let pool = blocking(|| KeyPool::resolve("anthropic", ENV_VAR)).await?;
            *self.auth.lock().unwrap() =
                resolve_auth_from_key(pool.current(), self.resolved_base_url.clone())?;
            debug!("reloaded Anthropic auth from env");
            Ok(())
        })
    }

    fn keys(&self) -> Option<KeyRotation<'_>> {
        KeyRotation::over(&self.key_pool, &self.auth, KeyHeader::Raw(API_KEY_HEADER))
    }

    fn fetch_usage(&self) -> BoxFuture<'_, Result<Option<ProviderUsage>, AgentError>> {
        Box::pin(async move {
            if !usage_eligible(
                &self.auth.lock().unwrap(),
                self.fallback_base_url.as_deref(),
                self.resolved_base_url.as_deref(),
            ) {
                return Ok(None);
            }
            let request = self.build_request(Method::GET, USAGE_PATH, &[OAUTH_BETA])?;
            let body_text = super::ok_text(&self.client, request).await?;
            let parsed: OauthUsage = serde_json::from_str(&body_text)?;
            Ok(Some(parsed.into()))
        })
    }
}

#[derive(Deserialize)]
struct ApiModelInfo {
    id: String,
    #[serde(default)]
    max_input_tokens: u32,
    #[serde(default)]
    max_tokens: Option<u32>,
}

/// Discovery entries for one /v1/models item: a synthesised `-1m` variant
/// (when the reported input window reaches 1M) followed by the base model.
/// The variant pins `context_window` to [`shared::LONG_CONTEXT_WINDOW`] --
/// that is what the suffix asserts -- while the base keeps whatever
/// discovery reported; zero-valued fields are treated as unreported.
///
/// The base id deliberately drops a window at or past 1M. Reaching it needs
/// the [`shared::LONG_CONTEXT_BETA`] header, which is gated on the `-1m`
/// suffix, so the base id would gauge against a million tokens the request
/// never asks for: compaction would never fire and the API would reject the
/// turn at 200K. Unreported lets the curated entry answer instead.
fn discovered_model_infos(m: ApiModelInfo) -> Vec<crate::model::ModelInfo> {
    let mut models = Vec::new();
    let context_window = (m.max_input_tokens > 0
        && m.max_input_tokens < shared::LONG_CONTEXT_WINDOW)
        .then_some(m.max_input_tokens);
    let max_output_tokens = m.max_tokens.filter(|&v| v > 0);
    if m.max_input_tokens >= shared::LONG_CONTEXT_WINDOW {
        models.push(crate::model::ModelInfo {
            id: format!("{}{}", m.id, shared::LONG_CONTEXT_SUFFIX),
            context_window: Some(shared::LONG_CONTEXT_WINDOW),
            max_output_tokens,
            ..Default::default()
        });
    }
    models.push(crate::model::ModelInfo {
        id: m.id,
        context_window,
        max_output_tokens,
        ..Default::default()
    });
    models
}

#[derive(Deserialize)]
struct ModelsPage {
    data: Vec<ApiModelInfo>,
    /// OpenAI-shaped `/v1/models` replies (older LiteLLM) omit it: one page.
    #[serde(default)]
    has_more: bool,
    last_id: Option<String>,
}

pub(crate) async fn parse_sse(
    mut events: SseBody,
    event_tx: &UnboundedSender<ProviderEvent>,
    display: ThinkingDisplay,
) -> Result<StreamResponse, AgentError> {
    let mut parser = shared::EventParser::new(display);

    while let Some(event) = events.try_next().await? {
        let Some(data) = event.data else {
            continue;
        };

        if parser
            .process(event.event.as_deref().unwrap_or_default(), &data, event_tx)?
            .is_break()
        {
            break;
        }
    }

    Ok(parser.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Canned, isolated_home, serve, sse_body, sse_event};
    use crate::{
        ContentBlock, EMPTY_RESPONSE_MARKER, InputTransformation, ProviderEvent, Role, StopReason,
        ThinkingConfig, TokenUsage,
    };
    use maki_storage::StateDir;
    use maki_storage::auth::{ProviderCredentials, save_provider_credentials};
    use serde_json::{Value, json};
    use shared::{DISPLACED_ERROR_PREFIX, build_wire_messages};
    use std::iter;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    #[test_case(400, "thinking.display: Input should be 'summarized' or 'omitted'", true ; "invalid_value")]
    #[test_case(422, "thinking.display: Extra inputs are not permitted", true ; "unprocessable")]
    #[test_case(400, "messages.3.content.0.thinking.signature: invalid", false ; "other_thinking_field")]
    #[test_case(500, "thinking.display: overloaded", false ; "server_error")]
    fn display_rejection_is_recognized(status: u16, message: &str, expected: bool) {
        let error = AgentError::Api {
            status,
            message: message.into(),
            retry_after: None,
        };
        assert_eq!(is_display_rejected(&error), expected);
    }

    const END_TURN: Canned = Canned::sse(
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
    );
    const DISPLAY_REJECTED: Canned = Canned::json(
        400,
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"thinking.display: Input should be 'summarized' or 'omitted'"}}"#,
    );
    const REFUSED_THEN_LATER: &[Canned] = &[DISPLAY_REJECTED, END_TURN, END_TURN];

    #[tokio::test]
    async fn rejected_updates_fall_back_to_summarized_for_good() {
        let (base_url, requests) = serve(REFUSED_THEN_LATER);
        let mut auth = ResolvedAuth::for_test(Some(base_url), Vec::new());
        auth.thinking_display = ThinkingDisplay::Updates;
        let provider = Anthropic::with_auth(Arc::new(Mutex::new(auth)), Timeouts::default());
        let model = Model::from_spec("anthropic/claude-sonnet-5-5").unwrap();
        let opts = RequestOptions {
            thinking: ThinkingConfig::Adaptive,
            ..Default::default()
        };
        let (tx, _rx) = unbounded_channel();
        let messages = [Message::user("hi".to_owned())];
        for _ in 0..2 {
            provider
                .stream_message(&model, &messages, "", &json!([]), &tx, opts, None)
                .await
                .unwrap();
        }

        let requests = requests.lock().unwrap();
        let sent: Vec<_> = requests
            .iter()
            .map(|request| {
                let betas = request.headers.values(BETA_HEADER).join(BETA_SEPARATOR);
                (
                    request.json()["thinking"]["display"].clone(),
                    betas.contains(DISPLAY_UPDATES_BETA),
                )
            })
            .collect();
        assert_eq!(
            sent,
            [
                (json!(DISPLAY_UPDATES), true),
                (json!("summarized"), false),
                (json!("summarized"), false),
            ]
        );
    }

    const THIRD_PARTY_BASE_URL: &str = "https://proxy.example.com/v1/messages";
    const FIRST_SAVED_KEY: &str = "sk-saved-before";
    const LATER_SAVED_KEY: &str = "sk-saved-after";
    const ENV_KEY: &str = "sk-env";
    const THINKING_SIGNATURE: &str = "sig";
    const PARSE_ERROR: &str = "expected value at line 1 column 12";
    const UNKNOWN_BLOCK_TYPE: &str = "server_tool_use";

    const USAGE_BODY: &str = r#"{
        "five_hour": {"utilization": 14.0, "resets_at": "2026-02-06T22:00:00+00:00"},
        "seven_day": {"utilization": 2.0,  "resets_at": "2026-02-09T00:00:00+00:00"},
        "limits": [
            {"kind": "session",       "group": "session", "percent": 14, "severity": "normal",
             "resets_at": "2026-02-06T22:00:00+00:00", "scope": null, "is_active": true},
            {"kind": "weekly_all",    "group": "weekly",  "percent": 2,  "severity": "normal",
             "resets_at": "2026-02-09T00:00:00+00:00", "scope": null, "is_active": false},
            {"kind": "weekly_scoped", "group": "weekly",  "percent": 3,  "severity": "normal",
             "resets_at": "2026-02-09T00:00:00+00:00",
             "scope": {"model": {"id": null, "display_name": "Fable"}, "surface": null},
             "is_active": false}
        ],
        "extra_usage": {"is_enabled": true, "monthly_limit": 15000, "used_credits": 233.0,
                        "utilization": 1.55, "currency": "USD", "decimal_places": 2},
        "spend": {
            "used":  {"amount_minor": 233,   "currency": "USD", "exponent": 2},
            "limit": {"amount_minor": 15000, "currency": "USD", "exponent": 2},
            "percent": 2, "severity": "normal", "enabled": true
        }
    }"#;

    #[test]
    fn parse_oauth_usage_response() {
        let parsed: OauthUsage = serde_json::from_str(USAGE_BODY).unwrap();
        let usage: ProviderUsage = parsed.into();
        assert!(usage.plan.is_none());
        assert_eq!(usage.limits.len(), 4);
        assert_eq!(usage.limits[0].label, "Current session");
        assert_eq!(usage.limits[0].percentage, Some(14));
        assert_eq!(usage.limits[0].reset_at, Some(1770415200000));
        assert_eq!(usage.limits[1].label, "Current week (all models)");
        assert_eq!(usage.limits[1].percentage, Some(2));
        assert_eq!(usage.limits[2].label, "Current week (Fable)");
        assert_eq!(usage.limits[2].percentage, Some(3));
        assert_eq!(usage.limits[3].label, "Usage credits");
        assert_eq!(usage.limits[3].percentage, Some(2));
        assert_eq!(usage.limits[3].reset_at, None);
        assert_eq!(usage.limits[3].detail.as_deref(), Some("$2.33 spent"));
    }

    #[test]
    fn parse_oauth_usage_windows_fallback() {
        let body = r#"{
            "five_hour":        {"utilization": 35.4, "resets_at": "2026-02-06T22:00:00+00:00"},
            "seven_day":        {"utilization": 14.0, "resets_at": "2026-02-09T00:00:00+00:00"},
            "seven_day_sonnet": {"utilization": 39.0, "resets_at": "2026-02-09T00:00:00+00:00"},
            "seven_day_opus":   {"utilization": 2.6,  "resets_at": "2026-02-09T00:00:00+00:00"},
            "extra_usage":      {"is_enabled": true, "used_credits": 233.0, "utilization": 2.0}
        }"#;
        let parsed: OauthUsage = serde_json::from_str(body).unwrap();
        let usage: ProviderUsage = parsed.into();
        assert_eq!(usage.limits.len(), 5);
        assert_eq!(usage.limits[0].label, "Current session");
        assert_eq!(usage.limits[0].percentage, Some(35));
        assert_eq!(usage.limits[0].reset_at, Some(1770415200000));
        assert_eq!(usage.limits[1].label, "Current week (all models)");
        assert_eq!(usage.limits[2].label, "Current week (Sonnet)");
        assert_eq!(usage.limits[3].label, "Current week (Opus)");
        assert_eq!(usage.limits[3].percentage, Some(3));
        assert_eq!(usage.limits[4].label, "Usage credits");
        assert_eq!(usage.limits[4].percentage, Some(2));
        assert_eq!(usage.limits[4].detail.as_deref(), Some("$2.33 spent"));
    }

    #[test]
    fn parse_oauth_usage_null_windows_skipped() {
        let body = r#"{
            "five_hour": {"utilization": 5.0, "resets_at": "not a timestamp"},
            "seven_day_opus": null,
            "extra_usage": {"is_enabled": true, "utilization": null}
        }"#;
        let parsed: OauthUsage = serde_json::from_str(body).unwrap();
        let usage: ProviderUsage = parsed.into();
        assert_eq!(usage.limits.len(), 1);
        assert_eq!(usage.limits[0].label, "Current session");
        assert_eq!(usage.limits[0].reset_at, None);
    }

    const EXTRA_BETA: &str = "files-api-2025-04-14";
    const SPACED_BETAS: &str = " files-api-2025-04-14 ,oauth-2025-04-20,";

    #[test_case(&[FAST_MODE_BETA], Some(OAUTH_BETA), &[FAST_MODE_BETA, OAUTH_BETA] ; "credential_beta_joins_makis")]
    #[test_case(&[OAUTH_BETA, FAST_MODE_BETA], Some(SPACED_BETAS), &[OAUTH_BETA, FAST_MODE_BETA, EXTRA_BETA] ; "shared_beta_sent_once")]
    #[test_case(&[], Some(OAUTH_BETA), &[OAUTH_BETA] ; "credential_beta_alone")]
    #[test_case(&[FAST_MODE_BETA], None, &[FAST_MODE_BETA] ; "makis_beta_alone")]
    #[test_case(&[], None, &[] ; "no_beta_no_header")]
    fn betas_go_out_in_one_header(betas: &[&str], credential: Option<&str>, expected: &[&str]) {
        let headers = credential
            .map(|beta| (BETA_HEADER.to_owned(), beta.to_owned()))
            .into_iter()
            .collect();
        let auth = ResolvedAuth::for_test(None, headers);

        let request = finish(&auth, Client::new().post(API_ORIGIN), betas).unwrap();

        let sent: Vec<_> = request.headers().get_all(BETA_HEADER).iter().collect();
        let line = expected.join(BETA_SEPARATOR);
        let expected: Vec<&str> = if expected.is_empty() {
            Vec::new()
        } else {
            vec![&line]
        };
        assert_eq!(sent, expected);
    }

    #[test_case("Authorization", None, true ; "bearer_default_url_eligible")]
    #[test_case("authorization", Some("https://api.anthropic.com/v1/messages"), true ; "bearer_anthropic_url_eligible")]
    #[test_case("authorization", Some("https://api.anthropic.com"), true ; "bearer_anthropic_origin_eligible")]
    #[test_case("x-api-key", None, false ; "api_key_not_eligible")]
    #[test_case("Authorization", Some("https://proxy.example.com/v1/messages"), false ; "foreign_base_url_not_eligible")]
    fn usage_eligibility(header: &str, base_url: Option<&str>, expected: bool) {
        let auth = crate::providers::ResolvedAuth::for_test(
            base_url.map(String::from),
            vec![(header.into(), "token".into())],
        );
        assert_eq!(usage_eligible(&auth, None, None), expected);
    }

    #[test]
    fn with_auth_keeps_third_party_endpoint_ineligible() {
        let auth = crate::providers::ResolvedAuth::for_test(
            Some(THIRD_PARTY_BASE_URL.into()),
            vec![("authorization".into(), "Bearer token".into())],
        );
        let provider = Anthropic::with_auth(
            Arc::new(Mutex::new(auth)),
            crate::providers::Timeouts::default(),
        );
        assert!(provider.resolved_base_url.is_none());
        assert!(!usage_eligible(
            &provider.auth.lock().unwrap(),
            None,
            provider.resolved_base_url.as_deref()
        ));
    }

    #[tokio::test]
    async fn reload_auth_keeps_caller_owned_credentials() {
        let headers = vec![("authorization".to_owned(), "Bearer gateway".to_owned())];
        let auth = crate::providers::ResolvedAuth::for_test(None, headers.clone());
        let provider = Anthropic::with_auth(
            Arc::new(Mutex::new(auth)),
            crate::providers::Timeouts::default(),
        )
        .with_fallback_base_url(Some(THIRD_PARTY_BASE_URL.into()));
        provider.reload_auth().await.unwrap();
        assert_eq!(provider.auth.lock().unwrap().header_list(), headers);
    }

    fn save_key(key: &str) {
        let creds = ProviderCredentials {
            api_key: key.into(),
            host: None,
        };
        save_provider_credentials(&StateDir::resolve().unwrap(), SLUG, &creds).unwrap();
    }

    #[test_case(None, LATER_SAVED_KEY ; "key_saved_after_construction")]
    #[test_case(Some(ENV_KEY), ENV_KEY ; "env_key_outranks_the_saved_one")]
    #[tokio::test]
    async fn reload_auth_picks_up_the_current_key(env_key: Option<&str>, expected: &str) {
        let _home = isolated_home();
        // SAFETY: Nextest runs each test in its own process.
        unsafe {
            match env_key {
                Some(key) => std::env::set_var(ENV_VAR, key),
                None => std::env::remove_var(ENV_VAR),
            }
        }
        save_key(FIRST_SAVED_KEY);
        let provider = Anthropic::new(Timeouts::default()).unwrap();
        save_key(LATER_SAVED_KEY);

        provider.reload_auth().await.unwrap();

        assert_eq!(
            provider.auth.lock().unwrap().header(API_KEY_HEADER),
            Some(expected)
        );
    }

    #[test_case(None, true ; "no_fallback_is_anthropic")]
    #[test_case(Some(THIRD_PARTY_BASE_URL), false ; "plugin_fallback_is_third_party")]
    fn fallback_base_url_decides_anthropic_api(fallback: Option<&str>, expected: bool) {
        let auth = crate::providers::ResolvedAuth::for_test(None, Vec::new());
        let provider = Anthropic::with_auth(
            Arc::new(Mutex::new(auth)),
            crate::providers::Timeouts::default(),
        )
        .with_fallback_base_url(fallback.map(String::from));
        let auth = provider.auth.lock().unwrap();
        assert_eq!(is_anthropic_api(provider.base_url(&auth)), expected);
    }

    #[test]
    fn usage_eligible_when_url_matches_configured_override() {
        let auth = crate::providers::ResolvedAuth::for_test(
            Some(THIRD_PARTY_BASE_URL.into()),
            vec![("Authorization".into(), "token".into())],
        );
        assert!(usage_eligible(&auth, None, Some(THIRD_PARTY_BASE_URL)));
        assert!(!usage_eligible(
            &auth,
            None,
            Some("https://other-proxy.example.com")
        ));
    }

    #[test_case("https://api.anthropic.com/v1/messages", "https://api.anthropic.com" ; "strips_messages_path")]
    #[test_case("https://proxy.example.com/v1/messages/", "https://proxy.example.com" ; "strips_messages_path_with_trailing_slash")]
    #[test_case("https://api.anthropic.com", "https://api.anthropic.com" ; "origin_unchanged")]
    #[test_case("http://localhost:8080/", "http://localhost:8080" ; "trims_trailing_slash")]
    #[test_case("https://api.anthropic.com/v1/messages?beta=true", "https://api.anthropic.com" ; "strips_query_string")]
    fn origin_normalizes(input: &str, expected: &str) {
        assert_eq!(origin(input), expected);
    }

    #[tokio::test]
    async fn parse_sse_text_and_usage() {
        let sse_data = b"\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":42,\"cache_creation_input_tokens\":5,\"cache_read_input_tokens\":8}}}\n\
\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\" world\"}}\n\
\n\
event: content_block_stop\n\
data: {\"type\":\"content_block_stop\"}\n\
\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":10}}\n\
\n\
event: message_stop\n\
data: {\"type\":\"message_stop\"}\n\n";

        let (tx, mut rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse_data), &tx, ThinkingDisplay::Summarized)
            .await
            .unwrap();

        assert_eq!(
            resp.usage,
            TokenUsage {
                input: 42,
                output: 10,
                cache_creation: 5,
                cache_read: 8,
                cost: None,
            }
        );
        assert!(
            matches!(&resp.message.content[0], ContentBlock::Text { text } if text == "Hello world")
        );
        assert_eq!(resp.stop_reason, Some(StopReason::EndTurn));

        let mut deltas = Vec::new();
        while let Ok(e) = rx.try_recv() {
            if let ProviderEvent::TextDelta { text: t } = e {
                deltas.push(t);
            }
        }
        assert_eq!(deltas, vec!["Hello", " world"]);
    }

    #[test_case(
        r#"{"input_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":0}"# ;
        "zeros_in_message_start"
    )]
    #[test_case(
        r#"{"input_tokens":42,"cache_creation_input_tokens":5,"cache_read_input_tokens":8}"# ;
        "same_counts_in_message_start"
    )]
    #[tokio::test]
    async fn parse_sse_usage_in_message_delta(start_usage: &str) {
        let sse_data = format!(
            "event: message_start\n\
data: {{\"type\":\"message_start\",\"message\":{{\"usage\":{start_usage}}}}}\n\
\n\
event: message_delta\n\
data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"input_tokens\":42,\"cache_creation_input_tokens\":5,\"cache_read_input_tokens\":8,\"output_tokens\":10}}}}\n\
\n\
event: message_stop\n\
data: {{\"type\":\"message_stop\"}}\n"
        );

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse_data), &tx, ThinkingDisplay::Summarized)
            .await
            .unwrap();

        assert_eq!(
            resp.usage,
            TokenUsage {
                input: 42,
                output: 10,
                cache_creation: 5,
                cache_read: 8,
                cost: None,
            }
        );
    }

    const COPILOT_NANO_AIU: u64 = 380_000;
    const COPILOT_USD: f64 = 0.0000038;

    #[test_case(json!({"total_nano_aiu": COPILOT_NANO_AIU}), Some(COPILOT_USD) ; "billed")]
    #[test_case(json!({"token_details": []}), None ; "no_total")]
    #[test_case(json!({"total_nano_aiu": COPILOT_NANO_AIU as f64}), Some(COPILOT_USD) ; "float_total")]
    #[test_case(json!({"total_nano_aiu": "375000"}), None ; "string_total")]
    #[test_case(json!("billed"), None ; "not_an_object")]
    #[tokio::test]
    async fn parse_sse_copilot_usage_prices_the_turn(copilot_usage: Value, cost: Option<f64>) {
        let sse_data = [
            sse_event(
                "message_start",
                &json!({"type": "message_start", "message": {"usage": {"input_tokens": 42}}}),
            ),
            sse_event(
                "message_delta",
                &json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "end_turn"},
                    "usage": {"output_tokens": 10},
                    "copilot_usage": copilot_usage,
                }),
            ),
            sse_event("message_stop", &json!({"type": "message_stop"})),
        ]
        .concat();

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse_data), &tx, ThinkingDisplay::Summarized)
            .await
            .unwrap();

        assert_eq!(
            resp.usage,
            TokenUsage {
                input: 42,
                output: 10,
                cache_creation: 0,
                cache_read: 0,
                cost,
            }
        );
        assert_eq!(resp.stop_reason, Some(StopReason::EndTurn));
    }

    const DROPPED_PATH: &str = "messages.1.content.0";
    const PREFIX_MISMATCH: &str = "prefix_binding_mismatch";
    const THINKING_DROPPED: &str = "thinking_dropped";
    const STARTED_INPUT_TOKENS: u32 = 42;
    const DELTA_OUTPUT_TOKENS: u32 = 10;

    fn dropped_thinking() -> InputTransformation {
        InputTransformation {
            kind: THINKING_DROPPED.into(),
            path: DROPPED_PATH.into(),
            reason: PREFIX_MISMATCH.into(),
        }
    }

    /// The wire form of [`dropped_thinking`], with a field this build ignores.
    fn dropped_thinking_entry() -> String {
        format!(
            r#"{{"type":"{THINKING_DROPPED}","path":"{DROPPED_PATH}","reason":"{PREFIX_MISMATCH}","block_index":3}}"#
        )
    }

    /// `start` and `delta` are the `input_transformations` arrays of the two
    /// events. `None` leaves the field out of the delta.
    async fn parse_transformations(start: &str, delta: Option<&str>) -> StreamResponse {
        let delta_field = delta
            .map(|list| format!(",\"input_transformations\":{list}"))
            .unwrap_or_default();
        let sse_data = format!(
            "event: message_start\n\
data: {{\"type\":\"message_start\",\"message\":{{\"usage\":{{\"input_tokens\":{STARTED_INPUT_TOKENS}}},\"input_transformations\":{start}}}}}\n\
\n\
event: message_delta\n\
data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"tool_use\"}},\"usage\":{{\"output_tokens\":{DELTA_OUTPUT_TOKENS}}}{delta_field}}}\n\
\n\
event: message_stop\n\
data: {{\"type\":\"message_stop\"}}\n"
        );
        let (tx, _rx) = unbounded_channel();
        parse_sse(sse_body(sse_data), &tx, ThinkingDisplay::Summarized)
            .await
            .unwrap()
    }

    #[test_case(None, true ; "from_message_start")]
    #[test_case(Some("[]"), false ; "fallback_delta_replaces_start")]
    #[tokio::test]
    async fn parse_sse_input_transformations(delta: Option<&str>, kept: bool) {
        let resp = parse_transformations(&format!("[{}]", dropped_thinking_entry()), delta).await;
        let expected = if kept {
            vec![dropped_thinking()]
        } else {
            Vec::new()
        };
        assert_eq!(resp.input_transformations, expected);
    }

    /// The field is in beta, so one odd entry must not cost the whole event,
    /// with the usage billed and the stop reason that keeps a tool loop going.
    #[tokio::test]
    async fn parse_sse_odd_input_transformation_keeps_the_event() {
        let list = format!(r#"[{{"path":"p"}},{}]"#, dropped_thinking_entry());
        let resp = parse_transformations(&list, Some(&list)).await;

        assert_eq!(
            (resp.usage.input, resp.usage.output),
            (
                u64::from(STARTED_INPUT_TOKENS),
                u64::from(DELTA_OUTPUT_TOKENS)
            )
        );
        assert_eq!(resp.stop_reason, Some(StopReason::ToolUse));
        assert_eq!(resp.input_transformations, vec![dropped_thinking()]);
    }

    #[tokio::test]
    async fn parse_sse_no_space_after_colon() {
        let sse_data = b"\
event:message_start\n\
data:{\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\
\n\
event:content_block_start\n\
data:{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\
\n\
event:content_block_delta\n\
data:{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"OK\"}}\n\
\n\
event:message_delta\n\
data:{\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\
\n\
event:message_stop\n\
data:{\"type\":\"message_stop\"}\n\n";

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse_data), &tx, ThinkingDisplay::Summarized)
            .await
            .unwrap();

        assert!(matches!(&resp.message.content[0], ContentBlock::Text { text } if text == "OK"));
        assert_eq!(resp.stop_reason, Some(StopReason::EndTurn));
        assert_eq!(resp.usage.input, 7);
        assert_eq!(resp.usage.output, 1);
    }

    #[tokio::test]
    async fn parse_sse_tool_use() {
        let sse_data = "\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10}}}\n\
\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"bash\"}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\"}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\" \\\"echo hi\\\"}\"}}\n\
\n\
event: content_block_stop\n\
data: {\"type\":\"content_block_stop\"}\n\
\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":5}}\n\n";

        let (tx, mut rx) = unbounded_channel();
        let resp = parse_sse(
            sse_body(sse_data.as_bytes()),
            &tx,
            ThinkingDisplay::Summarized,
        )
        .await
        .unwrap();

        let tools: Vec<_> = resp.message.tool_uses().collect();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].0, "tu_1");
        assert_eq!(tools[0].1, "bash");

        let starts: Vec<_> = iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|e| match e {
                ProviderEvent::ToolUseStart { id, name } => Some((id, name)),
                _ => None,
            })
            .collect();
        assert_eq!(starts, vec![("tu_1".to_string(), "bash".to_string())]);
    }

    fn text_block(text: &str) -> ContentBlock {
        ContentBlock::Text { text: text.into() }
    }

    fn thinking_block(thinking: &str) -> ContentBlock {
        ContentBlock::Thinking {
            thinking: thinking.into(),
            signature: Some(THINKING_SIGNATURE.into()),
            reasoning_id: None,
            progress_update: false,
        }
    }

    fn progress_update_block(thinking: &str) -> ContentBlock {
        ContentBlock::Thinking {
            thinking: thinking.into(),
            signature: Some(THINKING_SIGNATURE.into()),
            reasoning_id: None,
            progress_update: true,
        }
    }

    fn unsigned_thinking_block(thinking: &str) -> ContentBlock {
        ContentBlock::Thinking {
            thinking: thinking.into(),
            signature: None,
            reasoning_id: None,
            progress_update: false,
        }
    }

    fn message(role: Role, content: Vec<ContentBlock>) -> Message {
        Message {
            role,
            content,
            ..Default::default()
        }
    }

    /// `expected` names the (message, block) pairs that should carry a breakpoint.
    #[test_case(vec![Message::user("only".into())], &[(0, 0)] ; "single_message")]
    #[test_case(
        vec![
            Message::user("first".into()),
            message(Role::Assistant, vec![text_block("reply")]),
            message(Role::User, vec![
                ContentBlock::tool_result("t1", "ok", false),
                text_block("second"),
            ]),
        ],
        &[(1, 0), (2, 1)]
        ; "last_two_messages_only"
    )]
    #[test_case(
        vec![
            message(Role::Assistant, vec![
                thinking_block("hmm"),
                text_block("reply"),
                thinking_block("more"),
            ]),
            message(Role::Assistant, vec![thinking_block("stalled")]),
        ],
        &[(0, 1)]
        ; "skips_thinking_blocks"
    )]
    fn cache_control_placement(messages: Vec<Message>, expected: &[(usize, usize)]) {
        let json: Value = serde_json::to_value(build_wire_messages(&messages, &json!([]))).unwrap();

        let marked: Vec<(usize, usize)> = json
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .flat_map(|(msg_idx, msg)| {
                msg["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .filter(|(_, block)| block["cache_control"] == json!({"type": "ephemeral"}))
                    .map(move |(block_idx, _)| (msg_idx, block_idx))
            })
            .collect();
        assert_eq!(marked, expected);
    }

    #[test]
    fn blank_text_blocks_never_reach_the_wire() {
        let messages = vec![
            message(Role::Assistant, vec![text_block(" \n"), text_block("kept")]),
            message(Role::Assistant, vec![text_block("   ")]),
        ];
        let json: Value = serde_json::to_value(build_wire_messages(&messages, &json!([]))).unwrap();

        assert_eq!(json[0]["content"].as_array().unwrap().len(), 1);
        assert_eq!(json[0]["content"][0]["text"], "kept");
        assert_eq!(json[1]["content"].as_array().unwrap().len(), 1);
        assert_eq!(json[1]["content"][0]["text"], EMPTY_RESPONSE_MARKER);
    }

    #[test_case(
        vec![unsigned_thinking_block("summary"), text_block("reply")],
        json!([{"type": "text", "text": "reply"}])
        ; "unsigned_thinking_dropped"
    )]
    #[test_case(
        vec![thinking_block("hmm"), text_block("reply")],
        json!([
            {"type": "thinking", "thinking": "hmm", "signature": THINKING_SIGNATURE},
            {"type": "text", "text": "reply"},
        ])
        ; "signed_thinking_kept"
    )]
    #[test_case(
        vec![progress_update_block("update"), text_block("reply")],
        json!([
            {"type": "thinking", "thinking": "update", "signature": THINKING_SIGNATURE},
            {"type": "text", "text": "reply"},
        ])
        ; "progress_update_flag_stays_local"
    )]
    #[test_case(
        vec![unsigned_thinking_block("summary")],
        json!([{"type": "text", "text": EMPTY_RESPONSE_MARKER}])
        ; "only_unsigned_thinking_falls_back"
    )]
    fn wire_messages_replay_only_signed_thinking(content: Vec<ContentBlock>, expected: Value) {
        let messages = vec![message(Role::Assistant, content)];
        let json: Value =
            serde_json::to_value(shared::wire_messages(&messages, &json!([]))).unwrap();

        assert_eq!(json[0]["content"], expected);
    }

    fn unknown_block() -> ContentBlock {
        ContentBlock::Unknown(json!({"type": UNKNOWN_BLOCK_TYPE, "id": "srvtoolu_1"}))
    }

    /// A newer build's block is kept in history but never sent, and a message
    /// left with nothing else becomes the stand-in, never a request error.
    #[test_case(
        vec![unknown_block(), text_block("reply")],
        json!([{"type": "text", "text": "reply"}])
        ; "unknown_skipped"
    )]
    #[test_case(
        vec![unknown_block()],
        json!([{"type": "text", "text": EMPTY_RESPONSE_MARKER}])
        ; "only_unknown_falls_back"
    )]
    fn unknown_blocks_never_reach_the_wire(content: Vec<ContentBlock>, expected: Value) {
        let messages = vec![message(Role::Assistant, content)];
        let json: Value =
            serde_json::to_value(shared::wire_messages(&messages, &json!([]))).unwrap();

        assert_eq!(json[0]["content"], expected);
    }

    #[test]
    fn tool_result_with_trailing_image_serializes_valid_wire_blocks() {
        let messages = vec![Message {
            role: Role::User,
            content: vec![
                ContentBlock::tool_result("t1", "[image: pic.png 1KB]", false),
                ContentBlock::Image {
                    source: crate::ImageSource::new(
                        crate::ImageMediaType::Png,
                        std::sync::Arc::from("aGVsbG8="),
                    ),
                },
            ],
            ..Default::default()
        }];
        let wire = build_wire_messages(&messages, &json!([]));
        let json: Value = serde_json::to_value(&wire).unwrap();

        assert_eq!(json[0]["content"][0]["type"], "tool_result");
        assert_eq!(json[0]["content"][0]["tool_use_id"], "t1");
        assert_eq!(
            json[0]["content"][1],
            json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": "aGVsbG8=",
                },
                "cache_control": {"type": "ephemeral"},
            })
        );
    }

    const DEFERRED_TOOL: &str = "srv__fetch";
    const SEARCH_TEXT: &str = "Loaded 1 tool";

    fn deferred_tools() -> Value {
        json!([
            {"name": "read", "input_schema": {}},
            {"name": DEFERRED_TOOL, "input_schema": {}, "defer_loading": true},
            {"name": "tool_search", "input_schema": {}},
        ])
    }

    fn search_result(loaded: &[&str]) -> Vec<Message> {
        vec![Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "t1".into(),
                content: SEARCH_TEXT.into(),
                is_error: false,
                loaded_tools: loaded.iter().map(|s| s.to_string()).collect(),
            }],
            ..Default::default()
        }]
    }

    fn wire_content(messages: &[Message], tools: &Value) -> Value {
        let mut json: Value = serde_json::to_value(build_wire_messages(messages, tools)).unwrap();
        json[0]["content"].take()
    }

    /// The API rejects an unknown field on a saved `tool_use` with a 400, and
    /// the block stays in history, so one broken call would fail every later
    /// request in the session.
    #[test]
    fn broken_tool_call_wire_block_omits_the_input_error() {
        let messages = vec![message(
            Role::Assistant,
            vec![ContentBlock::invalid_tool_use(
                "tu_bad",
                "bash",
                PARSE_ERROR.to_owned(),
            )],
        )];
        let content = wire_content(&messages, &json!([]));
        assert_eq!(content[0]["id"], "tu_bad");
        assert_eq!(content[0].get("input_error"), None);
    }

    fn set_result<F: FnOnce(&mut String, &mut bool)>(messages: &mut [Message], f: F) {
        let ContentBlock::ToolResult {
            content, is_error, ..
        } = &mut messages[0].content[0]
        else {
            unreachable!()
        };
        f(content, is_error);
    }

    /// The API refuses a `tool_result` mixing references with anything else
    /// (verified live: "Tool definitions ... cannot be mixed with other
    /// content"), so the text moves to a sibling block. A name the request
    /// does not defer is dropped from the references, since the API rejects
    /// one it was not handed a definition for.
    #[test_case(&[DEFERRED_TOOL] ; "all_deferred")]
    #[test_case(&["gone__tool", DEFERRED_TOOL] ; "one_server_gone")]
    fn loaded_deferred_tools_replay_as_tool_references(loaded: &[&str]) {
        assert_eq!(
            wire_content(&search_result(loaded), &deferred_tools()),
            json!([
                {
                    "type": "tool_result",
                    "tool_use_id": "t1",
                    "content": [{"type": "tool_reference", "tool_name": DEFERRED_TOOL}],
                },
                {
                    "type": "text",
                    "text": SEARCH_TEXT,
                    "cache_control": {"type": "ephemeral"},
                },
            ])
        );
    }

    #[test_case(&["gone__tool"], json!([]) ; "unknown_name")]
    #[test_case(&[DEFERRED_TOOL], json!([{"name": DEFERRED_TOOL, "input_schema": {}}]) ; "name_no_longer_deferred")]
    fn unreferencable_loads_replay_as_text_only(loaded: &[&str], tools: Value) {
        assert_eq!(
            wire_content(&search_result(loaded), &tools)[0]["content"],
            json!([{"type": "text", "text": SEARCH_TEXT}])
        );
    }

    /// A deferred tool called straight from the catalog records its load
    /// even when the call failed.
    #[test]
    fn text_only_rebuilt_result_keeps_is_error() {
        let mut messages = search_result(&["gone__tool"]);
        set_result(&mut messages, |_, is_error| *is_error = true);
        assert_eq!(
            wire_content(&messages, &deferred_tools())[0]["is_error"],
            true
        );
    }

    /// Verified live: "all content must be type `text` if `is_error` is
    /// true". The reference must stay for the retry, so the flag goes.
    #[test]
    fn referenced_error_moves_flag_into_displaced_text() {
        let mut messages = search_result(&[DEFERRED_TOOL]);
        set_result(&mut messages, |_, is_error| *is_error = true);
        let content = wire_content(&messages, &deferred_tools());
        assert_eq!(content[0].get("is_error"), None);
        assert_eq!(
            content[0]["content"],
            json!([{"type": "tool_reference", "tool_name": DEFERRED_TOOL}])
        );
        assert_eq!(
            content[1]["text"],
            format!("{DISPLACED_ERROR_PREFIX}{SEARCH_TEXT}")
        );
    }

    /// The API rejects blank text blocks, whitespace-only included. The
    /// verbatim path is safe since it ships `content` as a string.
    #[test_case(&[DEFERRED_TOOL], |content| &content[1]["text"] ; "displaced")]
    #[test_case(&["gone__tool"], |content| &content[0]["content"][0]["text"] ; "in_place")]
    fn blank_loading_result_replays_the_marker(loaded: &[&str], text_at: fn(&Value) -> &Value) {
        let mut messages = search_result(loaded);
        set_result(&mut messages, |content, _| *content = " \n".into());
        let content = wire_content(&messages, &deferred_tools());
        assert_eq!(text_at(&content), EMPTY_RESPONSE_MARKER);
    }

    /// Parallel calls share one user message, and the API wants every
    /// `tool_result` ahead of other content, so displaced texts may not
    /// interleave with the results they came from.
    #[test]
    fn displaced_texts_follow_every_result_in_the_message() {
        const OTHER_DEFERRED: &str = "srv__list";
        const OTHER_TEXT: &str = "listed";
        let mut tools = deferred_tools();
        tools
            .as_array_mut()
            .unwrap()
            .push(json!({"name": OTHER_DEFERRED, "input_schema": {}, "defer_loading": true}));
        let mut messages = search_result(&[DEFERRED_TOOL]);
        messages[0].content.push(ContentBlock::ToolResult {
            tool_use_id: "t2".into(),
            content: OTHER_TEXT.into(),
            is_error: false,
            loaded_tools: vec![OTHER_DEFERRED.into()],
        });
        let content = wire_content(&messages, &tools);
        let kinds: Vec<&str> = content
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["type"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["tool_result", "tool_result", "text", "text"]);
        assert_eq!(content[2]["text"], SEARCH_TEXT);
        assert_eq!(content[3]["text"], OTHER_TEXT);
    }

    /// Every call to a deferred tool records its load, and only the first
    /// one in the request references it, so later outputs stay in their own
    /// result rather than in an unlabeled sibling text.
    #[test]
    fn a_tool_is_referenced_once_per_request() {
        const LATER_TEXT: &str = "second call";
        let mut messages = search_result(&[DEFERRED_TOOL]);
        let mut later = search_result(&[DEFERRED_TOOL]);
        set_result(&mut later, |content, _| *content = LATER_TEXT.into());
        messages.append(&mut later);

        let wire: Value =
            serde_json::to_value(build_wire_messages(&messages, &deferred_tools())).unwrap();
        assert_eq!(
            wire[1]["content"],
            json!([{
                "type": "tool_result",
                "tool_use_id": "t1",
                "content": [{"type": "text", "text": LATER_TEXT}],
                "cache_control": {"type": "ephemeral"},
            }])
        );
    }

    #[test]
    fn result_without_loads_replays_verbatim() {
        assert_eq!(
            wire_content(&search_result(&[]), &deferred_tools())[0]["content"],
            SEARCH_TEXT
        );
    }

    #[test]
    fn tools_cache_breakpoint_skips_deferred_definitions() {
        let tools = json!([
            {"name": "read", "input_schema": {}},
            {"name": DEFERRED_TOOL, "input_schema": {}, "defer_loading": true},
        ]);
        let wire = shared::build_wire_tools(&tools);
        assert_eq!(wire[0]["cache_control"], json!({"type": "ephemeral"}));
        assert!(wire[1].get("cache_control").is_none());
    }

    #[test]
    fn apply_fast_mode_sets_speed_on_capable_model() {
        let model = Model::from_spec("anthropic/claude-opus-4-8").unwrap();
        let mut body = json!({});
        let header = apply_fast_mode(
            &mut body,
            &model,
            RequestOptions {
                fast: true,
                ..Default::default()
            },
        );
        assert!(header);
        assert_eq!(body["speed"], json!("fast"));
    }

    #[test]
    fn apply_fast_mode_ignores_stale_flag_on_ineligible_model() {
        // Sonnet is not fast-capable, so opts.fast=true must still skip `speed`.
        let model = Model::from_spec("anthropic/claude-sonnet-4-5").unwrap();
        let mut body = json!({});
        let header = apply_fast_mode(
            &mut body,
            &model,
            RequestOptions {
                fast: true,
                ..Default::default()
            },
        );
        assert!(!header);
        assert!(body.get("speed").is_none());
    }

    #[test]
    fn apply_fast_mode_off_when_not_requested() {
        let model = Model::from_spec("anthropic/claude-opus-4-8").unwrap();
        let mut body = json!({});
        let header = apply_fast_mode(&mut body, &model, RequestOptions::default());
        assert!(!header);
        assert!(body.get("speed").is_none());
    }

    /// A configured base URL counts as first party for quota, but may be a
    /// gateway that rejects the header, so only the API itself gets it.
    #[test_case(json!({"thinking": {"type": "adaptive"}}), API_ORIGIN, true ; "thinking_anthropic_api")]
    #[test_case(json!({"thinking": {"type": "adaptive"}}), "https://gateway.example.com", false ; "thinking_configured_gateway")]
    #[test_case(json!({}), API_ORIGIN, false ; "no_thinking")]
    #[test_case(json!({"thinking": {"type": "adaptive"}}), "https://api.anthropic.com.corp.example", false ; "host_lookalike")]
    #[test_case(json!({"thinking": {"type": "adaptive"}}), "https://proxy.example/api.anthropic.com", false ; "host_in_path")]
    #[test_case(json!({"thinking": {"type": "adaptive"}}), "https://api.anthropic.com/v1/messages?beta=true", true ; "api_with_path_and_query")]
    fn reports_block_binding_gates(body: Value, base_url: &str, expected: bool) {
        assert_eq!(
            reports_block_binding(&body, is_anthropic_api(base_url)),
            expected
        );
    }

    #[test]
    fn long_context_spec_resolves_to_1m_window() {
        let model = Model::from_spec("anthropic/claude-opus-4-8-1m").unwrap();
        assert_eq!(model.id, "claude-opus-4-8-1m");
        assert_eq!(model.context_window, shared::LONG_CONTEXT_WINDOW);
        assert!(model.id.ends_with(shared::LONG_CONTEXT_SUFFIX));
        // The API has never heard of `-1m`, so strip it before sending.
        assert_eq!(shared::strip_long_context(&model.id), "claude-opus-4-8");
    }

    #[test]
    fn models_page_without_has_more_is_one_page() {
        let page: ModelsPage = serde_json::from_str(
            r#"{"object": "list", "data": [{"id": "claude-opus-5", "object": "model"}]}"#,
        )
        .unwrap();

        assert!(!page.has_more);
        assert_eq!(page.data[0].id, "claude-opus-5");
    }

    #[test]
    fn list_models_adds_1m_variant_from_max_input_tokens() {
        // The real /v1/models payload hides the 1M window in `max_input_tokens`.
        let page: ModelsPage = serde_json::from_str(
            r#"{
                "data": [
                    {"id": "claude-opus-4-8", "max_input_tokens": 1000000},
                    {"id": "claude-opus-4-5-20251101", "max_input_tokens": 200000}
                ],
                "has_more": false,
                "last_id": null
            }"#,
        )
        .unwrap();

        let mut models = Vec::new();
        for m in page.data {
            if m.max_input_tokens >= shared::LONG_CONTEXT_WINDOW {
                models.push(format!("{}{}", m.id, shared::LONG_CONTEXT_SUFFIX));
            }
            models.push(m.id);
        }
        models.sort();

        assert_eq!(
            models,
            vec![
                "claude-opus-4-5-20251101".to_string(),
                "claude-opus-4-8".to_string(),
                "claude-opus-4-8-1m".to_string(),
            ]
        );
    }

    const PAGE_WITHOUT_CURSOR: &[Canned] = &[Canned::json(
        200,
        r#"{"data": [{"id": "a"}], "has_more": true, "last_id": null}"#,
    )];
    const PAGE_A_WITH_MORE: Canned = Canned::json(
        200,
        r#"{"data": [{"id": "a"}], "has_more": true, "last_id": "a"}"#,
    );
    const TWO_PAGES: &[Canned] = &[
        PAGE_A_WITH_MORE,
        Canned::json(200, r#"{"data": [{"id": "b"}], "has_more": false}"#),
    ];
    const IGNORED_CURSOR: &[Canned] = &[PAGE_A_WITH_MORE, PAGE_A_WITH_MORE];

    #[test_case(PAGE_WITHOUT_CURSOR, &["a"] ; "stops_when_has_more_without_last_id")]
    #[test_case(IGNORED_CURSOR, &["a"] ; "stops_when_server_ignores_after_id")]
    #[test_case(TWO_PAGES, &["a", "b"] ; "follows_last_id_cursor")]
    #[tokio::test]
    async fn list_models_pagination(script: &'static [Canned], expected: &[&str]) {
        let (base_url, requests) = serve(script);
        let auth = crate::providers::ResolvedAuth::for_test(Some(base_url), Vec::new());
        let provider = Anthropic::with_auth(
            Arc::new(Mutex::new(auth)),
            crate::providers::Timeouts::default(),
        );

        let models = provider.list_models().await.unwrap();

        let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, expected);
        assert_eq!(requests.lock().unwrap().len(), script.len());
    }

    #[tokio::test]
    async fn parse_sse_overloaded_error() {
        let input = b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        let (tx, _rx) = unbounded_channel();
        let err = parse_sse(sse_body(input), &tx, ThinkingDisplay::Summarized)
            .await
            .unwrap_err();
        match err {
            AgentError::Api {
                status, message, ..
            } => {
                assert_eq!(status, 529);
                assert_eq!(message, "Overloaded");
            }
            other => panic!("expected Api error, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn parse_sse_unparseable_error() {
        let input = b"event: error\ndata: not-json\n\n";
        let (tx, _rx) = unbounded_channel();
        let err = parse_sse(sse_body(input), &tx, ThinkingDisplay::Summarized)
            .await
            .unwrap_err();
        match err {
            AgentError::Api {
                status, message, ..
            } => {
                assert_eq!(status, 400);
                assert_eq!(message, "not-json");
            }
            other => panic!("expected Api error, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn parse_sse_malformed_tool_json_keeps_the_error_for_dispatch() {
        let sse_data = "\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1}}}\n\
\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_2\",\"name\":\"read\"}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{broken\"}}\n\
\n\
event: content_block_stop\n\
data: {\"type\":\"content_block_stop\"}\n\
\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":1}}\n\n";

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(
            sse_body(sse_data.as_bytes()),
            &tx,
            ThinkingDisplay::Summarized,
        )
        .await
        .unwrap();

        let tools: Vec<_> = resp.message.tool_uses_with_input_errors().collect();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].1, "read");
        assert_eq!(*tools[0].2, Value::Object(Default::default()));
        assert!(
            tools[0].3.is_some_and(|e| e.contains("line 1")),
            "input error: {:?}",
            tools[0].3
        );
    }

    #[tokio::test]
    async fn parse_sse_thinking_blocks() {
        let sse_data = b"\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5}}}\n\
\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Let me\"}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\" think\"}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig123\"}}\n\
\n\
event: content_block_stop\n\
data: {\"type\":\"content_block_stop\"}\n\
\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\
\n\
event: content_block_stop\n\
data: {\"type\":\"content_block_stop\"}\n\
\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n";

        let (tx, mut rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse_data), &tx, ThinkingDisplay::Summarized)
            .await
            .unwrap();

        assert!(
            matches!(&resp.message.content[0], ContentBlock::Thinking { thinking, signature, .. }
                if thinking == "Let me think" && *signature == Some("sig123".to_string()))
        );
        assert!(matches!(&resp.message.content[1], ContentBlock::Text { text } if text == "Hello"));

        let thinking_deltas: Vec<_> = iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|e| match e {
                ProviderEvent::ThinkingDelta { text } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(thinking_deltas, vec!["Let me", " think"]);
    }

    const PROGRESS_UPDATE: &str = "Found the bug. Fixing it next.";

    #[test_case(ThinkingDisplay::Updates, true ; "updates_tags_the_block")]
    #[test_case(ThinkingDisplay::Summarized, false ; "summarized_keeps_it_thinking")]
    #[tokio::test]
    async fn parse_sse_progress_update(display: ThinkingDisplay, tagged: bool) {
        let sse_data = format!(
            "\
event: content_block_start\n\
data: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}}}\n\
\n\
event: content_block_delta\n\
data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"signature_delta\",\"signature\":\"reasoning\"}}}}\n\
\n\
event: content_block_stop\n\
data: {{\"type\":\"content_block_stop\",\"index\":0}}\n\
\n\
event: content_block_start\n\
data: {{\"type\":\"content_block_start\",\"index\":1,\"content_block\":{{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}}}\n\
\n\
event: content_block_delta\n\
data: {{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{{\"type\":\"thinking_delta\",\"thinking\":\"{PROGRESS_UPDATE}\"}}}}\n\
\n\
event: content_block_delta\n\
data: {{\"type\":\"content_block_delta\",\"index\":1,\"delta\":{{\"type\":\"signature_delta\",\"signature\":\"update\"}}}}\n\
\n\
event: content_block_stop\n\
data: {{\"type\":\"content_block_stop\",\"index\":1}}\n\
\n\
event: message_delta\n\
data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":3}}}}\n\n"
        );

        let (tx, mut rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse_data.as_bytes()), &tx, display)
            .await
            .unwrap();

        let flags: Vec<_> = resp
            .message
            .content
            .iter()
            .map(|block| {
                matches!(
                    block,
                    ContentBlock::Thinking {
                        progress_update: true,
                        ..
                    }
                )
            })
            .collect();
        assert_eq!(flags, [false, tagged]);
        let events: Vec<_> = iter::from_fn(|| rx.try_recv().ok())
            .map(|event| match event {
                ProviderEvent::ProgressUpdate { text } => (true, text),
                ProviderEvent::ThinkingDelta { text } => (false, text),
                other => panic!("unexpected event {other:?}"),
            })
            .collect();
        assert_eq!(events, [(tagged, PROGRESS_UPDATE.to_owned())]);
    }

    #[tokio::test]
    async fn parse_sse_redacted_thinking() {
        let sse_data = b"\
event: message_start\n\
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5}}}\n\
\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"opaque_data\"}}\n\
\n\
event: content_block_stop\n\
data: {\"type\":\"content_block_stop\"}\n\
\n\
event: content_block_start\n\
data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\
\n\
event: content_block_delta\n\
data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n\
\n\
event: content_block_stop\n\
data: {\"type\":\"content_block_stop\"}\n\
\n\
event: message_delta\n\
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n";

        let (tx, _rx) = unbounded_channel();
        let resp = parse_sse(sse_body(sse_data), &tx, ThinkingDisplay::Summarized)
            .await
            .unwrap();

        assert!(
            matches!(&resp.message.content[0], ContentBlock::RedactedThinking { data } if data == "opaque_data")
        );
        assert!(matches!(&resp.message.content[1], ContentBlock::Text { text } if text == "Hi"));
    }

    #[test]
    fn api_model_info_deserializes_discovery_metadata() {
        let m: ApiModelInfo = serde_json::from_value(json!({
            "id": "claude-x",
            "max_input_tokens": 200_000,
            "max_tokens": 64_000,
        }))
        .unwrap();
        assert_eq!(m.max_input_tokens, 200_000);
        assert_eq!(m.max_tokens, Some(64_000));

        // Fields absent from the response must not fail deserialization.
        let m: ApiModelInfo = serde_json::from_value(json!({ "id": "claude-x" })).unwrap();
        assert_eq!(m.max_input_tokens, 0);
        assert_eq!(m.max_tokens, None);
    }

    #[test]
    fn discovered_metadata_flows_into_model_info() {
        let infos = discovered_model_infos(ApiModelInfo {
            id: "claude-x".into(),
            max_input_tokens: 200_000,
            max_tokens: Some(64_000),
        });
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].context_window, Some(200_000));
        assert_eq!(infos[0].max_output_tokens, Some(64_000));

        // Zero means the API did not report the field.
        let infos = discovered_model_infos(ApiModelInfo {
            id: "claude-x".into(),
            max_input_tokens: 0,
            max_tokens: Some(0),
        });
        assert_eq!(infos[0].context_window, None);
        assert_eq!(infos[0].max_output_tokens, None);
    }

    #[test]
    fn long_context_model_gets_pinned_1m_variant() {
        let infos = discovered_model_infos(ApiModelInfo {
            id: "claude-x".into(),
            max_input_tokens: shared::LONG_CONTEXT_WINDOW,
            max_tokens: Some(64_000),
        });
        assert_eq!(infos.len(), 2);
        assert_eq!(
            infos[0].id,
            format!("claude-x{}", shared::LONG_CONTEXT_SUFFIX)
        );
        assert_eq!(infos[0].context_window, Some(shared::LONG_CONTEXT_WINDOW));
        assert_eq!(infos[0].max_output_tokens, Some(64_000));
        // Only the suffixed id may claim 1M; the base leaves the window
        // unreported so the curated 200K stands and compaction still fires.
        assert_eq!(infos[1].id, "claude-x");
        assert_eq!(infos[1].context_window, None);
    }

    /// The window the gauge trusts must match the window the request gets:
    /// the 1M beta header is suffix-gated, so a base id that inherited a
    /// discovered 1M would overrun the API's 200K cap with no compaction.
    #[test]
    fn discovered_1m_does_not_widen_the_base_id() {
        let infos = discovered_model_infos(ApiModelInfo {
            id: "claude-sonnet-4-5".into(),
            max_input_tokens: shared::LONG_CONTEXT_WINDOW,
            max_tokens: Some(64_000),
        });
        crate::model_registry::set_known_models("anthropic", infos);
        let base = Model::from_spec("anthropic/claude-sonnet-4-5").unwrap();
        assert_eq!(base.context_window, 200_000);
        let long = Model::from_spec("anthropic/claude-sonnet-4-5-1m").unwrap();
        assert_eq!(long.context_window, shared::LONG_CONTEXT_WINDOW);
        crate::model_registry::set_known_models("anthropic", Vec::new());
    }
}
