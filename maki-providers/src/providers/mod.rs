use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::iter;
use std::pin::Pin;
use std::str::from_utf8;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Buf;
use futures::stream::try_unfold;
use futures::{Stream, TryStreamExt};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::header::{HeaderMap, HeaderName};
use reqwest::redirect::Policy;
use reqwest::{Client, ClientBuilder, Proxy, Request, RequestBuilder, Response};
use serde::Deserialize;
use serde_json::Value;
use sse_stream::{Error as SseError, Sse, SseByteStream};
use tokio::time::timeout;
use tracing::{debug, warn};

use maki_storage::auth::{
    OAuthTokens, delete_tokens, load_tokens_async, lock_tokens_async, save_tokens,
};
use maki_storage::{StateDir, blocking};

use crate::AgentError;
use crate::headers::{
    HeaderError, header_name, header_pairs, header_value, overlay, parse_headers,
};
use crate::http::{error_chain, proxy_env};
use crate::retry::RetryPolicy;

pub(crate) mod anthropic;
pub(crate) mod aperture;
pub(crate) mod catalog;
pub(crate) mod codec;
pub(crate) mod copilot;
pub mod custom;
pub(crate) mod google;
pub(crate) mod llama_cpp;
pub(crate) mod local;
pub(crate) mod managed_auth;
pub(crate) mod oauth_loopback;
pub(crate) mod ollama;
pub(crate) mod openai;
pub(crate) mod openai_compat;
pub mod opencode;
pub mod plugin;
#[cfg(test)]
pub(crate) mod wire_fixture;
pub(crate) mod xai;
pub(crate) mod zai;

const UNMAPPED_SSE_ERROR_STATUS: u16 = 400;
const EMPTY_SSE_ERROR_MESSAGE: &str = "provider sent an error frame with no detail";
pub(crate) const UNAUTHORIZED_STATUS: u16 = 401;
const BAD_REQUEST_STATUS: u16 = 400;
const AUTHORIZATION_HEADER: &str = "authorization";
const BEARER_PREFIX: &str = "Bearer ";
const NOT_AN_OBJECT: &str = "tool input must be a JSON object";
const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');
#[cfg(test)]
const TEST_HEADERS_INVALID: &str = "a test's auth headers must parse";

/// Boxed so [`ok_sse`] can name the events its parse closure takes.
pub(crate) type SseBody = Pin<Box<dyn Stream<Item = Result<Sse, AgentError>> + Send>>;

fn bearer_value(api_key: &str) -> String {
    format!("{BEARER_PREFIX}{api_key}")
}

pub fn user_agent() -> &'static str {
    concat!(
        "maki/v",
        env!("CARGO_PKG_VERSION"),
        "-g",
        env!("GIT_SHORT_HASH")
    )
}

/// Decode a tool call's JSON arguments. Empty arguments are valid, since a
/// tool without parameters sends none. `Err` carries why the arguments are
/// not a JSON object, which dispatch reports instead of validating an empty
/// object. Valid JSON like `null` is an error too: the call goes back to the
/// API in every later request, and Anthropic rejects any input that is not
/// an object with a 400, which leaves the session stuck.
pub(crate) fn parse_tool_input(tool: &str, arguments: &str) -> Result<Value, String> {
    let arguments = arguments.trim();
    if arguments.is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    match serde_json::from_str::<Value>(arguments) {
        Ok(input @ Value::Object(_)) => {
            debug!(tool = %tool, json = %arguments, "tool input JSON");
            Ok(input)
        }
        Ok(_) => {
            warn!(tool = %tool, json = %arguments, "tool input is not a JSON object");
            Err(format!("{NOT_AN_OBJECT}, got `{arguments}`"))
        }
        Err(e) => {
            warn!(error = %e, tool = %tool, json = %arguments, "malformed tool JSON");
            Err(e.to_string())
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    pub connect: Duration,
    pub stream: Duration,
    pub low_speed: Duration,
    pub retry: RetryPolicy,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            stream: Duration::from_secs(300),
            low_speed: Duration::from_secs(30),
            retry: RetryPolicy::default(),
        }
    }
}

impl From<&maki_config::ProviderConfig> for Timeouts {
    fn from(config: &maki_config::ProviderConfig) -> Self {
        Self {
            connect: config.connect_timeout,
            stream: config.stream_timeout,
            low_speed: config.low_speed_timeout,
            retry: config.into(),
        }
    }
}

/// Reading, refreshing and writing tokens has to happen as one turn. Whoever
/// queued behind a peer here is holding a copy the peer already spent, and
/// replaying a rotated refresh token gets the whole family revoked, so the
/// tokens are loaded again once the lock is in hand.
///
/// `rejected` is the access token a 401 was just served for, and it is what
/// separates the two reasons to be here. Disk holding something else means a
/// peer already rotated and its copy is all we need; disk holding the same
/// token means only a real refresh gets us out of the loop, whatever the
/// expiry clock says, because that clock is wrong exactly when a server
/// revokes early or the local time drifts.
///
/// Only a 400 or 401 from the token endpoint, its answer for a dead refresh
/// token, deletes the token file. Anything else keeps it (a 429, a 5xx, a
/// firewall's 403, a proxy's login page, a dropped connection): a token kept
/// by mistake costs one failed refresh, one deleted by mistake a new login.
pub(crate) async fn refreshed_tokens(
    dir: &StateDir,
    provider: &str,
    rejected: Option<&str>,
    refresh: impl AsyncFnOnce(&OAuthTokens) -> Result<OAuthTokens, AgentError>,
) -> Result<OAuthTokens, AgentError> {
    // The file lock is held across the refresh request, so two processes never
    // spend the same refresh token.
    let _lock = lock_tokens_async(dir, provider).await;
    let current = load_tokens_async(dir, provider).await.ok_or_else(|| {
        AgentError::api(
            UNAUTHORIZED_STATUS,
            format!("{provider} OAuth tokens not found on disk"),
        )
    })?;
    if rejected.is_none_or(|stale| current.access != stale) && !current.is_expired() {
        return Ok(current);
    }
    let fresh = match refresh(&current).await {
        Ok(fresh) => fresh,
        Err(e) => {
            let cleared = grant_refused(&e);
            warn!(provider, cleared, error = %e, "OAuth refresh failed");
            if cleared {
                let (dir, owned) = (dir.clone(), provider.to_owned());
                let _ = blocking(move || delete_tokens(&dir, &owned)).await;
            }
            return Err(e);
        }
    };
    let (dir, owned) = (dir.clone(), provider.to_owned());
    let (fresh, saved) = blocking(move || {
        let saved = save_tokens(&dir, &owned, &fresh);
        (fresh, saved)
    })
    .await;
    // Not `?`: every caller reads an error here as "these credentials are
    // dead" and falls back to other auth, so a full disk would log the user
    // out over a refresh that actually succeeded. The run keeps the token
    // it just got and the next start refreshes again.
    if let Err(e) = saved {
        warn!(provider, error = %e, "could not persist refreshed OAuth tokens");
    }
    Ok(fresh)
}

pub(crate) fn grant_refused(error: &AgentError) -> bool {
    matches!(
        error,
        AgentError::Api {
            status: BAD_REQUEST_STATUS | UNAUTHORIZED_STATUS,
            ..
        }
    )
}

/// Whether `held` must give way to the stored tokens: it expired, or a peer
/// rotated, cleared or logged in. A stored copy older than `held` is a failed
/// save whose refresh token may be spent, so it waits until `held` expires.
pub(crate) fn needs_refresh(stored: Option<&OAuthTokens>, held: Option<&OAuthTokens>) -> bool {
    match (stored, held) {
        (Some(stored), Some(held)) => held.is_expired() || stored.expires > held.expires,
        (None, None) => false,
        _ => true,
    }
}

/// The credentials and the headers that ride with them: what a plugin's
/// `auth` hook or a provider's own login produced, with `[<slug>.headers]`
/// over the top. Kept by name in a [`HeaderMap`], so nothing can append a
/// second copy of a header (see [`crate::headers`]).
#[derive(Clone)]
pub struct ResolvedAuth {
    pub base_url: Option<String>,
    headers: HeaderMap,
    /// Header names that came from `[<slug>.headers]`. They win over anything
    /// the provider sets afterwards, so a key rotation cannot drop a gateway
    /// credential that replaced the built-in auth header.
    config_headers: Vec<HeaderName>,
    /// `[<slug>] top_p`, carried with the auth so whoever the slug's
    /// credentials reach (aperture routes, catalog sub-providers) sends it.
    pub top_p: Option<f64>,
}

impl ResolvedAuth {
    /// The only way to build auth, so every provider picks up
    /// `[<slug>.headers]` from `providers.toml`. Skipping it would silently
    /// ignore the user's config, which is why there is no slug-less
    /// constructor outside of tests.
    pub fn new(slug: &str, headers: Vec<(String, String)>) -> Result<Self, AgentError> {
        let mut auth = Self {
            base_url: None,
            headers: parse_headers(headers).map_err(|e| header_error(slug, &e))?,
            config_headers: Vec::new(),
            top_p: None,
        };
        if let Some(def) = maki_config::providers::ProvidersConfig::load().get(slug) {
            auth.apply_config_headers(slug, &def.headers)?;
            auth.top_p = def.top_p;
        }
        Ok(auth)
    }

    /// Fold `[<slug>.headers]` in, expanding `${VAR}` from the environment. An
    /// unset or empty variable fails the whole provider (see
    /// `maki_config::expand_env`), matching the MCP path.
    fn apply_config_headers(
        &mut self,
        slug: &str,
        headers: &BTreeMap<String, String>,
    ) -> Result<(), AgentError> {
        let mut expanded = Vec::with_capacity(headers.len());
        for (name, value) in headers {
            let value = maki_config::expand_env(value).map_err(|var| {
                AgentError::Config {
                    message: format!(
                        "provider '{slug}' header '{name}': environment variable '{var}' is unset or empty"
                    ),
                }
            })?;
            expanded.push((name, value));
        }
        let configured = parse_headers(expanded).map_err(|e| header_error(slug, &e))?;
        overlay(&mut self.headers, &configured);
        self.config_headers.extend(configured.keys().cloned());
        Ok(())
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        from_utf8(self.headers.get(name)?.as_bytes()).ok()
    }

    pub fn headers(&self) -> impl Iterator<Item = (&str, &str)> {
        header_pairs(&self.headers)
    }

    /// The access token behind the bearer header, so a 401 retry can say which
    /// token it was using.
    pub(crate) fn access_token(&self) -> Option<&str> {
        let (scheme, token) = self
            .header(AUTHORIZATION_HEADER)?
            .split_at_checked(BEARER_PREFIX.len())?;
        scheme.eq_ignore_ascii_case(BEARER_PREFIX).then_some(token)
    }

    /// No credentials, not even `[<slug>.headers]`: what an auth cell holds
    /// until its declaration's credentials resolve. Never sent, since
    /// `plugin::create` resolves the headers again first.
    pub(crate) fn withheld() -> Self {
        Self {
            base_url: None,
            headers: HeaderMap::new(),
            config_headers: Vec::new(),
            top_p: None,
        }
    }

    pub fn bearer(slug: &str, api_key: &str) -> Result<Self, AgentError> {
        Self::new(
            slug,
            vec![(AUTHORIZATION_HEADER.into(), bearer_value(api_key))],
        )
    }

    pub fn with_base_url(mut self, base_url: Option<String>) -> Self {
        self.base_url = base_url;
        self
    }

    /// Set the header carrying the API key, unless `[<slug>.headers]` already
    /// owns that name: the config value is the one the gateway expects.
    fn set_key_header(&mut self, name: &str, value: &str) -> Result<(), HeaderError> {
        let name = header_name(name)?;
        if self.config_headers.contains(&name) {
            return Ok(());
        }
        let value = header_value(name.as_str(), value)?;
        self.headers.insert(name, value);
        Ok(())
    }

    /// Replace a same-name header (case-insensitive), never add a second one.
    pub(crate) fn set_header(&mut self, name: &str, value: &str) -> Result<(), HeaderError> {
        let value = header_value(name, value)?;
        self.headers.insert(header_name(name)?, value);
        Ok(())
    }

    /// The request with these headers laid over everything the provider put
    /// on it. Last, and it hands back a built [`Request`], so nothing the
    /// provider adds can land on top of the user's value or beside it.
    pub fn finish(&self, builder: RequestBuilder) -> Result<Request, AgentError> {
        let mut request = builder.build()?;
        overlay(request.headers_mut(), &self.headers);
        Ok(request)
    }

    #[cfg(test)]
    pub(crate) fn for_test(base_url: Option<String>, headers: Vec<(String, String)>) -> Self {
        Self {
            base_url,
            headers: parse_headers(headers).expect(TEST_HEADERS_INVALID),
            config_headers: Vec::new(),
            top_p: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn header_list(&self) -> Vec<(String, String)> {
        self.headers()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect()
    }
}

fn header_error(slug: &str, error: &HeaderError) -> AgentError {
    AgentError::Config {
        message: format!("provider '{slug}': {error}"),
    }
}

pub(crate) fn with_prefix<'a>(
    prefix: &Option<String>,
    system: &'a str,
    buf: &'a mut String,
) -> &'a str {
    match prefix {
        Some(p) => {
            *buf = format!("{p}\n\n{system}");
            buf
        }
        None => system,
    }
}

pub(crate) fn resolve_base_url(slug: &str) -> Option<String> {
    let config = maki_config::providers::ProvidersConfig::load();
    maki_config::providers::resolve_base_url(slug, config.get(slug))
}

pub(crate) fn urlenc(s: &str) -> String {
    utf8_percent_encode(s, UNRESERVED).to_string()
}

#[derive(Deserialize)]
pub(crate) struct SseErrorPayload {
    pub error: SseErrorDetail,
}

/// Every field is optional because rejecting any one shape throws away the whole error, and a
/// half-filled error frame still tells us an outage happened. `code` in particular arrives as a
/// string, a number or `null` depending on the provider.
#[derive(Deserialize)]
pub(crate) struct SseErrorDetail {
    #[serde(default)]
    pub r#type: String,
    #[serde(default)]
    pub code: Value,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub metadata: Option<SseErrorMetadata>,
}

/// OpenRouter puts its machine-readable tag here rather than in `type`.
#[derive(Deserialize)]
pub(crate) struct SseErrorMetadata {
    #[serde(default)]
    pub error_type: String,
}

/// A streamed error rides inside a plain 200 response, so this tag is the only clue we get about
/// what went wrong and whether waiting will help.
pub(crate) fn sse_error_status(tag: &str) -> Option<u16> {
    Some(match tag {
        "overloaded_error" | "server_is_overloaded" => 529,
        "service_unavailable_error" | "provider_overloaded" => 503,
        "provider_unavailable" => 502,
        "api_error" | "server_error" => 500,
        "rate_limit_error" | "rate_limit_exceeded" | "tokens" => 429,
        "request_too_large" => 413,
        "not_found_error" => 404,
        "permission_error" => 403,
        "billing_error" | "insufficient_quota" => 402,
        "authentication_error" | "invalid_api_key" => 401,
        _ => return None,
    })
}

/// A numeric `code` is a literal HTTP status, which some routers (OpenRouter) send instead of a
/// tag. Reading it as a tag would discard the only signal about whether a retry can help.
fn code_status(code: &Value) -> Option<u16> {
    let status = match code {
        Value::Number(n) => u16::try_from(n.as_u64()?).ok()?,
        Value::String(s) => s.parse().ok()?,
        _ => return None,
    };
    (100..600).contains(&status).then_some(status)
}

impl SseErrorPayload {
    pub fn into_agent_error(self) -> AgentError {
        let status = sse_error_status(self.error.code.as_str().unwrap_or_default())
            .or_else(|| code_status(&self.error.code))
            .or_else(|| sse_error_status(&self.error.r#type))
            .or_else(|| {
                self.error
                    .metadata
                    .as_ref()
                    .and_then(|m| sse_error_status(&m.error_type))
            })
            .unwrap_or(UNMAPPED_SSE_ERROR_STATUS);
        if self.error.message.trim().is_empty() {
            return AgentError::api(status, EMPTY_SSE_ERROR_MESSAGE);
        }
        AgentError::api(status, self.error.message)
    }
}

impl Timeouts {
    /// The connect and stall bounds every request to a provider runs under.
    /// No total cap: a slow but moving download is not a dead one. The read
    /// timeout is one window from the send to the response head, so sending
    /// the request body counts against it where curl counted those bytes as
    /// progress, and is then re-armed by every frame of the body, which
    /// stands in for curl's window of under a byte per second.
    pub fn bound(&self, builder: ClientBuilder) -> ClientBuilder {
        builder
            .connect_timeout(self.connect)
            .read_timeout(self.low_speed)
    }
}

/// Where every client in the crate starts, so a side request (OAuth, the
/// catalogs) shares the providers' redirect, proxy and trust rules. Redirects
/// stay off: a 3xx reaches [`AgentError::from_response`] and a key header is
/// never replayed cross-origin. HTTP/1.1 stays pinned in case a dependency
/// turns on reqwest's http2 feature. The user agent is the client's default,
/// which reqwest only adds to a request that names none, so a user agent anyone
/// else sets replaces maki's instead of going out beside it.
pub fn client_builder() -> ClientBuilder {
    with_system_trust(
        Client::builder()
            .redirect(Policy::none())
            .http1_only()
            .user_agent(user_agent())
            .proxy(Proxy::custom(|url| proxy_env().proxy_for(url.as_str()))),
    )
}

/// Trust comes from the platform verifier, which on Linux reads
/// `SSL_CERT_FILE` the way curl did. There `crate::tls` also accepts a
/// self-signed CA certificate from the store as the server's own, as curl did.
/// A store it cannot load leaves the builder as it is, so the build fails the
/// same way and says why. Root certificates set on the builder afterwards are
/// ignored, so a client with its own CA bundle (MCP's `ca_file`) skips this.
pub fn with_system_trust(builder: ClientBuilder) -> ClientBuilder {
    #[cfg(webpki_store)]
    if let Some(config) = crate::tls::store_config() {
        return builder.tls_backend_preconfigured(config);
    }
    builder
}

/// A store that cannot be loaded (a stale `SSL_CERT_FILE`, a container
/// without CA roots) must not take maki down at startup, so the client is
/// built without roots instead and every TLS connect fails with the reason,
/// as under curl.
pub(crate) fn http_client(timeouts: Timeouts) -> Client {
    timeouts
        .bound(client_builder())
        .build()
        .unwrap_or_else(|error| {
            warn!(%error, "no trust roots could be loaded, TLS connections will fail");
            timeouts
                .bound(client_builder())
                .tls_certs_only(iter::empty())
                .build()
                .expect("an HTTP client without trust roots always builds")
        })
}

/// `Client::execute` arms the timeouts as it is called, so the send and the
/// read of the response sit together here, the one place `execute` appears
/// (bedrock excepted, which signs and sends its own request).
pub(crate) async fn send_request<T, F, Fut>(
    client: &Client,
    request: Request,
    read: F,
) -> Result<T, AgentError>
where
    F: FnOnce(Response) -> Fut,
    Fut: Future<Output = Result<T, AgentError>>,
{
    let response = client.execute(request).await?;
    read(response).await
}

/// For the flows that decide per status themselves.
pub(crate) async fn status_and_text(
    client: &Client,
    request: Request,
) -> Result<(u16, String), AgentError> {
    send_request(client, request, |response| async move {
        let status = response.status().as_u16();
        Ok((status, response.text().await?))
    })
    .await
}

/// The body of a 200, or the response read as an API error.
pub(crate) async fn ok_text(client: &Client, request: Request) -> Result<String, AgentError> {
    send_request(client, request, |response| async move {
        if response.status().as_u16() != 200 {
            return Err(AgentError::from_response(response).await);
        }
        Ok(response.text().await?)
    })
    .await
}

/// A 200 handed to the SSE parser, anything else read as an API error.
pub(crate) async fn ok_sse<T, F, Fut>(
    client: &Client,
    request: Request,
    stream_timeout: Duration,
    parse: F,
) -> Result<T, AgentError>
where
    F: FnOnce(SseBody) -> Fut,
    Fut: Future<Output = Result<T, AgentError>>,
{
    send_request(client, request, |response| async move {
        if response.status().as_u16() != 200 {
            return Err(AgentError::from_response(response).await);
        }
        parse(sse_events(body_chunks(response), stream_timeout)).await
    })
    .await
}

/// The body in the chunks it arrives in. A stall is an io timeout, so it
/// retries as transient and never as the stream deadline, and the URL is left
/// out before the error is worded.
fn body_chunks(
    response: Response,
) -> impl Stream<Item = Result<impl Buf + Send, AgentError>> + Send {
    response.bytes_stream().map_err(|e| {
        let kind = if e.is_timeout() {
            io::ErrorKind::TimedOut
        } else {
            io::ErrorKind::Other
        };
        io::Error::new(kind, error_chain(&e.without_url())).into()
    })
}

/// The events the SSE parsers take. Every chunk re-arms `stream_timeout`, also
/// one that completes no event, so a server's keep-alive comments hold a slow
/// stream open.
pub(crate) fn sse_events<S, B>(chunks: S, stream_timeout: Duration) -> SseBody
where
    S: Stream<Item = Result<B, AgentError>> + Send + 'static,
    B: Buf + Send + 'static,
{
    let chunks = try_unfold(Box::pin(chunks), move |mut chunks| async move {
        match timeout(stream_timeout, chunks.try_next()).await {
            Ok(chunk) => Ok(chunk?.map(|chunk| (chunk, chunks))),
            Err(_) => Err(AgentError::Timeout {
                secs: stream_timeout.as_secs(),
            }),
        }
    });
    Box::pin(SseByteStream::new(chunks).map_err(sse_error))
}

fn sse_error(error: SseError) -> AgentError {
    match error {
        SseError::Body(source) => source
            .downcast()
            .map_or_else(|other| io::Error::other(other).into(), |error| *error),
        malformed => io::Error::new(io::ErrorKind::InvalidData, malformed).into(),
    }
}

#[derive(Clone, Debug)]
pub struct KeyPool {
    keys: Arc<Vec<String>>,
    index: Arc<AtomicUsize>,
}

impl KeyPool {
    pub fn from_env(env_var: &str) -> Result<Self, AgentError> {
        let raw = std::env::var(env_var).map_err(|_| AgentError::NotConfigured {
            message: format!("{env_var} not set"),
        })?;
        let keys: Vec<String> = raw
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if keys.is_empty() {
            return Err(AgentError::NotConfigured {
                message: format!("{env_var} is empty"),
            });
        }
        Ok(Self::from_keys(keys))
    }

    pub fn resolve(slug: &str, env_var: &str) -> Result<Self, AgentError> {
        if let Ok(pool) = Self::from_env(env_var) {
            debug!(slug, keys = pool.len(), "resolved API key from env");
            return Ok(pool);
        }
        if let Some(key) = Self::key_from_file(slug) {
            debug!(slug, "resolved API key from saved credentials");
            return Ok(Self::from_keys(vec![key]));
        }
        if let Some(key) = Self::key_from_config(slug) {
            debug!(slug, "resolved API key from providers.toml");
            return Ok(Self::from_keys(vec![key]));
        }
        Err(AgentError::NotConfigured {
            message: format!(
                "{env_var} not set and no saved credentials for '{slug}': run `maki auth login {slug}`"
            ),
        })
    }

    /// Whether both pools hold the same keys, whatever position each is at.
    pub(crate) fn same_keys(&self, other: &Self) -> bool {
        self.keys == other.keys
    }

    fn key_from_file(slug: &str) -> Option<String> {
        let dir = maki_storage::StateDir::resolve().ok()?;
        maki_storage::auth::load_provider_credentials(&dir, slug).map(|c| c.api_key)
    }

    fn key_from_config(slug: &str) -> Option<String> {
        maki_config::providers::ProvidersConfig::load()
            .get(slug)
            .and_then(|d| d.api_key.clone())
    }

    /// For callers that already hold the keys, rather than a source to resolve
    /// them from.
    pub fn from_keys(keys: Vec<String>) -> Self {
        Self {
            keys: Arc::new(keys),
            index: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn current(&self) -> &str {
        &self.keys[self.index.load(Ordering::Relaxed) % self.keys.len()]
    }

    pub fn rotate(&self) -> bool {
        if self.keys.len() <= 1 {
            return false;
        }
        self.index.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn len(&self) -> usize {
        self.keys.len()
    }
}

/// Where a provider's key lands in its auth headers. Two shapes cover every
/// provider we have, and an enum keeps "how a key becomes a header" in one
/// place instead of one closure per provider.
#[derive(Clone, Copy)]
pub enum KeyHeader {
    /// `Authorization: Bearer <key>`.
    Bearer,
    /// The key verbatim, in a provider specific header (`x-api-key`,
    /// `x-goog-api-key`).
    Raw(&'static str),
}

impl KeyHeader {
    fn name(self) -> &'static str {
        match self {
            Self::Bearer => AUTHORIZATION_HEADER,
            Self::Raw(name) => name,
        }
    }

    fn value(self, key: &str) -> String {
        match self {
            Self::Bearer => bearer_value(key),
            Self::Raw(_) => key.to_string(),
        }
    }

    pub fn auth(self, slug: &str, key: &str) -> Result<ResolvedAuth, AgentError> {
        ResolvedAuth::new(slug, vec![(self.name().into(), self.value(key))])
    }
}

/// A provider's keys and the auth they are written into.
pub struct KeyRotation<'a> {
    pool: &'a KeyPool,
    auth: &'a Mutex<ResolvedAuth>,
    header: KeyHeader,
}

impl<'a> KeyRotation<'a> {
    pub fn new(pool: &'a KeyPool, auth: &'a Mutex<ResolvedAuth>, header: KeyHeader) -> Self {
        Self { pool, auth, header }
    }

    /// The rotation for a provider whose pool is only there when it resolved
    /// its own keys.
    pub(crate) fn over(
        pool: &'a Option<KeyPool>,
        auth: &'a Mutex<ResolvedAuth>,
        header: KeyHeader,
    ) -> Option<Self> {
        Some(Self::new(pool.as_ref()?, auth, header))
    }

    /// How many keys a walk can try before it is back where it started.
    pub fn key_count(&self) -> usize {
        self.pool.len()
    }

    /// Advance to the next key and refresh only the header carrying it, so the
    /// resolved `base_url` and any `[<slug>.headers]` survive the rotation.
    pub fn rotate(&self) -> bool {
        if !self.pool.rotate() {
            return false;
        }
        let name = self.header.name();
        if let Err(error) = self
            .auth
            .lock()
            .unwrap()
            .set_key_header(name, &self.header.value(self.pool.current()))
        {
            warn!(header = name, %error, "the next key cannot be sent, keeping the current one");
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    use maki_storage::auth::{load_tokens, save_tokens};
    use tempfile::TempDir;

    use super::*;
    use crate::retry::RetryKind;
    use futures::{StreamExt, stream};
    use test_case::test_case;
    use tokio::time::sleep;

    use crate::test_support::{Canned, serve, sse_body, transport::LOOPBACK_HOST};

    const KEEP_ALIVE: &[u8] = b": keep-alive\n\n";
    const LAST_EVENT: &[u8] = b"data: done\n\n";
    const LAST_DATA: &str = "done";
    const ERROR_MESSAGE: &str = "Our servers are currently overloaded. Please try again later.";
    const PARSE_FAILED: &str = "SSE error payload should deserialize";
    const UNAVAILABLE_STATUS: u16 = 502;
    const UNAVAILABLE_TAG: &str = "provider_unavailable";
    const TEST_PROVIDER: &str = "openai";
    const PROXY_LOGIN_PAGE: &str = "<html><body>Sign in to continue</body></html>";
    const ON_DISK: &str = "on-disk-access";
    const FRESH: &str = "fresh-access";
    const REFRESHED: &str = "refresh should have run";
    const NOT_REFRESHED: &str = "refresh should not have run";
    const EXPIRED: u64 = 0;
    const SOONER: u64 = u64::MAX - 1;
    const LATER: u64 = u64::MAX;
    const SSE_HEAD: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
    const CHUNKED_HEAD: &[u8] = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n";
    /// Wide enough for a loaded machine to answer the response head within
    /// it, since the read timeout covers the head as well as the body.
    const SHORT: Duration = Duration::from_millis(500);
    const LONG: Duration = Duration::from_secs(10);
    /// Long enough for a caller polling the file lock to get in if the lock
    /// ever stops covering the request. Correct code never lets it in, so a
    /// slow machine can't fail the test, only make it miss a regression.
    const REFRESH_OVERLAP: Duration = Duration::from_millis(200);
    const REDIRECT_STATUS: u16 = 302;
    const REDIRECT_TARGET: &str = "http://127.0.0.1:9/";
    const REDIRECT_SCRIPT: &[Canned] = &[Canned {
        status: REDIRECT_STATUS,
        headers: &[("location", REDIRECT_TARGET)],
        body: "",
        path: None,
    }];

    #[test]
    fn parse_tool_input_treats_empty_arguments_as_no_arguments() {
        let empty = Value::Object(Default::default());
        assert_eq!(parse_tool_input("batch", "").unwrap(), empty);
        assert_eq!(parse_tool_input("batch", "  ").unwrap(), empty);
    }

    #[test]
    fn parse_tool_input_returns_the_json_error() {
        let err = parse_tool_input("bash", "{broken").unwrap_err();
        assert!(err.contains("line 1"), "err: {err}");
    }

    #[test_case("null" ; "null")]
    #[test_case("[]" ; "array")]
    #[test_case("\"ls\"" ; "string")]
    fn parse_tool_input_rejects_json_that_is_not_an_object(arguments: &str) {
        let err = parse_tool_input("bash", arguments).unwrap_err();
        assert!(err.starts_with(NOT_AN_OBJECT), "err: {err}");
    }

    fn state_with_tokens(access: &str) -> TempDir {
        let dir = TempDir::new().expect("temp dir");
        let state = StateDir::from_path(dir.path().to_path_buf());
        save_tokens(
            &state,
            TEST_PROVIDER,
            &OAuthTokens {
                access: access.into(),
                refresh: "refresh".into(),
                expires: u64::MAX,
                account_id: None,
            },
        )
        .expect("save tokens");
        dir
    }

    async fn fresh_tokens(_: &OAuthTokens) -> Result<OAuthTokens, AgentError> {
        Ok(OAuthTokens {
            access: FRESH.into(),
            refresh: "refresh".into(),
            expires: u64::MAX,
            account_id: None,
        })
    }

    #[test_case(Some(ON_DISK), FRESH,  REFRESHED     ; "the rejected token is the one on disk")]
    #[test_case(Some("older"), ON_DISK, NOT_REFRESHED ; "a peer already rotated it")]
    #[test_case(None,          ON_DISK, NOT_REFRESHED ; "not expired and nothing was rejected")]
    #[tokio::test]
    async fn refreshed_tokens_forces_a_refresh_only_for_the_rejected_token(
        rejected: Option<&str>,
        expected: &str,
        reason: &str,
    ) {
        let dir = state_with_tokens(ON_DISK);
        let state = StateDir::from_path(dir.path().to_path_buf());
        let got = refreshed_tokens(&state, TEST_PROVIDER, rejected, fresh_tokens)
            .await
            .expect("refresh");
        assert_eq!(got.access, expected, "{reason}");
    }

    #[test_case(AgentError::api(503, ERROR_MESSAGE), true  ; "server_error_keeps_tokens")]
    #[test_case(AgentError::api(429, ERROR_MESSAGE), true  ; "rate_limit_keeps_tokens")]
    #[test_case(AgentError::api(403, ERROR_MESSAGE), true  ; "firewall_block_keeps_tokens")]
    #[test_case(AgentError::from(serde_json::from_str::<Value>(PROXY_LOGIN_PAGE).unwrap_err()), true ; "proxy_login_page_keeps_tokens")]
    #[test_case(AgentError::api(400, ERROR_MESSAGE), false ; "invalid_grant_clears_tokens")]
    #[test_case(AgentError::api(401, ERROR_MESSAGE), false ; "unauthorized_clears_tokens")]
    #[tokio::test]
    async fn refreshed_tokens_clears_only_a_dead_token(error: AgentError, kept: bool) {
        let dir = state_with_tokens(ON_DISK);
        let state = StateDir::from_path(dir.path().to_path_buf());
        refreshed_tokens(&state, TEST_PROVIDER, Some(ON_DISK), async |_| Err(error))
            .await
            .expect_err("refresh should fail");
        assert_eq!(load_tokens(&state, TEST_PROVIDER).is_some(), kept);
    }

    #[tokio::test]
    async fn refreshed_tokens_spends_a_token_once_between_concurrent_callers() {
        let dir = state_with_tokens(ON_DISK);
        let state = StateDir::from_path(dir.path().to_path_buf());
        let refreshes = AtomicUsize::new(0);
        let refresh = async |tokens: &OAuthTokens| {
            refreshes.fetch_add(1, Ordering::Relaxed);
            sleep(REFRESH_OVERLAP).await;
            fresh_tokens(tokens).await
        };
        let (first, second) = tokio::join!(
            refreshed_tokens(&state, TEST_PROVIDER, Some(ON_DISK), refresh),
            refreshed_tokens(&state, TEST_PROVIDER, Some(ON_DISK), refresh),
        );
        assert_eq!(refreshes.load(Ordering::Relaxed), 1);
        assert_eq!(first.expect("first caller").access, FRESH);
        assert_eq!(second.expect("second caller").access, FRESH);
    }

    #[test_case(Some(EXPIRED), Some(EXPIRED), true  ; "held_expired")]
    #[test_case(Some(LATER),   Some(SOONER),  true  ; "peer_rotated")]
    #[test_case(None,          Some(LATER),   true  ; "peer_cleared_the_tokens")]
    #[test_case(Some(SOONER),  Some(LATER),   false ; "older_copy_after_failed_save")]
    fn needs_refresh_tracks_peers_but_not_a_failed_save(
        stored: Option<u64>,
        held: Option<u64>,
        expected: bool,
    ) {
        let tokens = |access: &str, expires| OAuthTokens {
            access: access.into(),
            refresh: "refresh".into(),
            expires,
            account_id: None,
        };
        let stored = stored.map(|expires| tokens(ON_DISK, expires));
        let held = held.map(|expires| tokens(FRESH, expires));
        assert_eq!(needs_refresh(stored.as_ref(), held.as_ref()), expected);
    }

    // Codex only admits the overload in `code`, and anything we cannot place has to stay a plain
    // 400 so a user mistake is not retried forever: https://github.com/tontinton/maki/issues/777
    #[test_case(r#""type":"service_unavailable_error","code":"server_is_overloaded""#, 529, true  ; "code_beats_type")]
    #[test_case(r#""type":"service_unavailable_error""#,                               503, true  ; "absent_code")]
    #[test_case(r#""type":"service_unavailable_error","code":null"#,                   503, true  ; "null_code")]
    #[test_case(r#""type":"rate_limit_error","code":429"#,                             429, true  ; "numeric_code")]
    #[test_case(r#""code":429"#,                                                       429, true  ; "numeric_code_alone")]
    #[test_case(r#""code":502,"metadata":{"error_type":"provider_unavailable"}"#,      502, true  ; "openrouter_provider_unavailable")]
    #[test_case(r#""code":null,"metadata":{"error_type":"provider_unavailable"}"#,     502, true  ; "metadata_provider_unavailable")]
    #[test_case(r#""code":null,"metadata":{"error_type":"provider_overloaded"}"#,      503, true  ; "metadata_provider_overloaded")]
    #[test_case(r#""code":null,"metadata":{"error_type":"rate_limit_exceeded"}"#,      429, true  ; "metadata_rate_limit")]
    #[test_case(r#""code":401"#,                                                       401, false ; "numeric_auth_status")]
    #[test_case(r#""type":"invalid_request_error","code":"invalid_value""#,            400, false ; "unknown_tags")]
    fn sse_error_payload_status(tags: &str, status: u16, retryable: bool) {
        let payload: SseErrorPayload = serde_json::from_str(&format!(
            r#"{{"error":{{{tags},"message":"{ERROR_MESSAGE}"}}}}"#
        ))
        .expect(PARSE_FAILED);
        let err = payload.into_agent_error();

        assert_eq!(
            err.to_string(),
            format!("API error ({status}): {ERROR_MESSAGE}")
        );
        assert_eq!(err.is_retryable(), retryable);
    }

    // A frame that only says "the upstream is down" must survive parsing, or the turn ends with an
    // empty assistant message and no retry.
    #[test_case(Some(ERROR_MESSAGE), ERROR_MESSAGE           ; "message_present")]
    #[test_case(None,                EMPTY_SSE_ERROR_MESSAGE ; "message_key_absent")]
    #[test_case(Some(""),            EMPTY_SSE_ERROR_MESSAGE ; "message_empty")]
    #[test_case(Some("   "),         EMPTY_SSE_ERROR_MESSAGE ; "message_blank")]
    fn sse_error_payload_without_message_still_classifies(message: Option<&str>, expected: &str) {
        let mut error = serde_json::json!({
            "code": UNAVAILABLE_STATUS,
            "metadata": { "error_type": UNAVAILABLE_TAG },
        });
        if let Some(message) = message {
            error["message"] = message.into();
        }
        let payload: SseErrorPayload =
            serde_json::from_value(serde_json::json!({ "error": error })).expect(PARSE_FAILED);
        let err = payload.into_agent_error();

        assert_eq!(
            err.to_string(),
            format!("API error ({UNAVAILABLE_STATUS}): {expected}")
        );
        assert!(err.is_retryable());
    }

    #[test_case("a b", "a%20b" ; "space")]
    #[test_case("a:b", "a%3Ab" ; "colon")]
    #[test_case("abc", "abc"   ; "passthrough")]
    #[test_case("-_.~", "-_.~" ; "unreserved_marks")]
    #[test_case("é", "%C3%A9"  ; "multibyte")]
    #[test_case("+/%=", "%2B%2F%25%3D" ; "reserved")]
    fn urlenc_encodes(input: &str, expected: &str) {
        assert_eq!(urlenc(input), expected);
    }

    #[test_case("Bearer sk-1", Some(KEY_1) ; "canonical_scheme")]
    #[test_case("bearer sk-1", Some(KEY_1) ; "lowercase_scheme")]
    #[test_case("Basic sk-1", None         ; "other_scheme")]
    #[test_case("Bear", None               ; "shorter_than_the_scheme")]
    fn access_token_ignores_scheme_case(value: &str, expected: Option<&str>) {
        let auth = ResolvedAuth::for_test(None, vec![(AUTHORIZATION_HEADER.into(), value.into())]);
        assert_eq!(auth.access_token(), expected);
    }

    #[tokio::test(start_paused = true)]
    async fn a_keep_alive_comment_re_arms_the_stream_deadline() {
        let chunks = stream::iter([KEEP_ALIVE, KEEP_ALIVE, LAST_EVENT]).then(|chunk| async move {
            sleep(SHORT * 2 / 3).await;
            Ok(chunk)
        });
        let event = sse_events(chunks, SHORT).try_next().await.unwrap();
        assert_eq!(
            event.and_then(|event| event.data).as_deref(),
            Some(LAST_DATA)
        );
    }

    #[test_case("retry: 5\nmade-up: field\nno colon\ndata: a\n\n", &["a"] ; "fields_no_parser_reads_are_skipped")]
    #[test_case("data: a\ndata: b\n\n", &["a\nb"]                         ; "data_lines_of_one_event_are_joined")]
    #[test_case("data: a\r\n\r\ndata: b\r\r", &["a", "b"]                 ; "every_line_ending_ends_an_event")]
    #[test_case("data: a\n\ndata: b\n", &["a"]                             ; "an_event_cut_before_its_blank_line_is_dropped")]
    #[tokio::test]
    async fn events_follow_the_sse_framing_rules(body: &str, expected: &[&str]) {
        let events: Vec<Sse> = sse_body(body).try_collect().await.unwrap();
        let data: Vec<_> = events
            .iter()
            .filter_map(|event| event.data.as_deref())
            .collect();
        assert_eq!(data, expected);
    }

    /// Reads the request head, answers `head` and then sends nothing until
    /// the returned sender is dropped. hyper drops a response that arrives
    /// before the request went out, so the server must not answer on accept.
    fn stalled_sse_server(head: &'static [u8]) -> (String, mpsc::Sender<()>) {
        let listener = TcpListener::bind((LOOPBACK_HOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (hold, held) = mpsc::channel::<()>();
        thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let request_head = BufReader::new(&conn)
                .lines()
                .map_while(Result::ok)
                .take_while(|line| !line.is_empty());
            request_head.for_each(drop);
            conn.write_all(head).unwrap();
            let _ = held.recv();
        });
        (format!("http://{LOOPBACK_HOST}:{port}/"), hold)
    }

    /// The provider client without the shell's proxy, so a request goes where
    /// the test points it.
    fn direct_client(timeouts: Timeouts) -> Client {
        let builder = client_builder().no_proxy();
        timeouts.bound(builder).build().unwrap()
    }

    async fn first_sse_event(
        client: &Client,
        url: &str,
        stream: Duration,
    ) -> Result<Option<Sse>, AgentError> {
        let request = client.get(url).build()?;
        send_request(client, request, |response| async move {
            sse_events(body_chunks(response), stream).try_next().await
        })
        .await
    }

    fn is_io_timeout(error: &AgentError) -> bool {
        matches!(error, AgentError::Io(e) if e.kind() == io::ErrorKind::TimedOut)
    }

    fn is_stream_timeout(error: &AgentError) -> bool {
        matches!(error, AgentError::Timeout { .. })
    }

    #[test_case(SHORT, LONG, is_io_timeout, RetryKind::Transient  ; "a_stalled_body_is_an_io_timeout")]
    #[test_case(LONG, SHORT, is_stream_timeout, RetryKind::Timeout ; "the_stream_deadline_is_its_own_kind")]
    #[tokio::test]
    async fn the_shorter_bound_fires_first(
        low_speed: Duration,
        stream: Duration,
        expected: fn(&AgentError) -> bool,
        kind: RetryKind,
    ) {
        let (url, _hold) = stalled_sse_server(SSE_HEAD);
        let client = direct_client(Timeouts {
            low_speed,
            stream,
            ..Timeouts::default()
        });
        let error = first_sse_event(&client, &url, stream).await.unwrap_err();
        assert!(expected(&error), "{error}");
        assert_eq!(error.retry_kind(), Some(kind));
    }

    #[tokio::test]
    async fn a_body_cut_mid_stream_retries_as_transient() {
        let (url, hold) = stalled_sse_server(CHUNKED_HEAD);
        drop(hold);
        let client = direct_client(Timeouts::default());
        let error = first_sse_event(&client, &url, LONG).await.unwrap_err();
        assert!(
            matches!(&error, AgentError::Io(e) if e.kind() == io::ErrorKind::Other),
            "{error}"
        );
        assert_eq!(error.retry_kind(), Some(RetryKind::Transient));
    }

    #[tokio::test]
    async fn a_redirect_is_read_as_the_api_error_it_is() {
        let (base_url, requests) = serve(REDIRECT_SCRIPT);
        let client = direct_client(Timeouts::default());
        let error = async {
            let request = client.get(base_url.as_str()).build()?;
            ok_text(&client, request).await
        }
        .await
        .unwrap_err();
        assert!(
            matches!(
                error,
                AgentError::Api {
                    status: REDIRECT_STATUS,
                    ..
                }
            ),
            "{error}"
        );
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[test]
    fn key_pool_single_key_current() {
        let pool = KeyPool::from_keys(vec!["sk-1".into()]);
        assert_eq!(pool.current(), "sk-1");
        assert_eq!(pool.len(), 1);
    }

    #[test]
    fn key_pool_single_key_rotate_returns_false() {
        let pool = KeyPool::from_keys(vec!["sk-1".into()]);
        assert!(!pool.rotate());
        assert_eq!(pool.current(), "sk-1");
    }

    #[test]
    fn key_pool_multi_key_rotates() {
        let pool = KeyPool::from_keys(vec!["sk-1".into(), "sk-2".into(), "sk-3".into()]);
        assert_eq!(pool.current(), "sk-1");
        assert!(pool.rotate());
        assert_eq!(pool.current(), "sk-2");
        assert!(pool.rotate());
        assert_eq!(pool.current(), "sk-3");
    }

    #[test]
    fn key_pool_wraps_around() {
        let pool = KeyPool::from_keys(vec!["a".into(), "b".into()]);
        pool.rotate();
        pool.rotate();
        assert_eq!(pool.current(), "a");
    }

    #[test]
    fn resolve_from_env() {
        let env_var = format!("MAKI_TEST_KEY_{}", fastrand::u32(..));
        unsafe { std::env::set_var(&env_var, "from-env") };
        let pool = KeyPool::resolve("test_slug", &env_var).unwrap();
        unsafe { std::env::remove_var(&env_var) };
        assert_eq!(pool.current(), "from-env");
    }

    #[test]
    fn resolve_env_supports_comma_separated() {
        let env_var = format!("MAKI_TEST_MULTI_{}", fastrand::u32(..));
        unsafe { std::env::set_var(&env_var, "sk-1, sk-2, sk-3") };
        let pool = KeyPool::resolve("test_slug", &env_var).unwrap();
        unsafe { std::env::remove_var(&env_var) };
        assert_eq!(pool.current(), "sk-1");
        assert!(pool.rotate());
        assert_eq!(pool.current(), "sk-2");
    }

    #[test]
    fn resolve_returns_error_when_nothing_found() {
        let slug = format!("test_resolve_none_{}", fastrand::u32(..));
        let env_var = format!("MAKI_TEST_KEY_NONE_{}", fastrand::u32(..));
        match KeyPool::resolve(&slug, &env_var) {
            Err(AgentError::NotConfigured { message }) => {
                assert!(message.contains(&env_var) || message.contains(&slug));
            }
            other => panic!("expected NotConfigured error, got {:?}", other.err()),
        }
    }

    const TEST_SLUG: &str = "gateway";
    const GATEWAY_HEADER: &str = "CF-Access-Client-Id";
    const GATEWAY_ID: &str = "client-id";
    const GATEWAY_URL: &str = "https://gw.internal/v1";
    const GATEWAY_CRED: &str = "Basic gateway-cred";

    fn config_headers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn header_value(auth: &ResolvedAuth, name: &str) -> Option<String> {
        auth.header(name).map(str::to_owned)
    }

    fn test_bearer(key: &str) -> ResolvedAuth {
        ResolvedAuth::for_test(None, vec![(AUTHORIZATION_HEADER.into(), bearer_value(key))])
    }

    #[test]
    fn config_headers_append_unknown_and_replace_same_name() {
        let mut auth = test_bearer("sk-1");
        auth.apply_config_headers(
            TEST_SLUG,
            &config_headers(&[
                (GATEWAY_HEADER, GATEWAY_ID),
                // Case differs from the built-in header on purpose: appending
                // instead of replacing would send two credentials.
                ("Authorization", "Basic other"),
            ]),
        )
        .unwrap();
        assert_eq!(auth.header_list().len(), 2);
        assert_eq!(
            header_value(&auth, AUTHORIZATION_HEADER).as_deref(),
            Some("Basic other")
        );
        assert_eq!(
            header_value(&auth, GATEWAY_HEADER).as_deref(),
            Some(GATEWAY_ID)
        );
    }

    #[test]
    fn config_headers_unset_var_names_slug_header_and_var() {
        let var = format!("MAKI_TEST_GATEWAY_UNSET_{}", fastrand::u32(..));
        let mut auth = test_bearer("sk-1");
        let err = auth
            .apply_config_headers(
                TEST_SLUG,
                &config_headers(&[(GATEWAY_HEADER, &format!("${{{var}}}"))]),
            )
            .unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains(TEST_SLUG), "got: {msg}");
        assert!(msg.contains(GATEWAY_HEADER), "got: {msg}");
        assert!(msg.contains(&var), "got: {msg}");
    }

    const KEY_1: &str = "sk-1";
    const KEY_2: &str = "sk-2";
    const SECOND_BEARER: &str = "Bearer sk-2";
    const RAW_KEY_HEADER: &str = "x-api-key";
    const TRACE_HEADER: &str = "x-trace";
    const TRACE_ID: &str = "trace-1";

    fn two_key_pool() -> KeyPool {
        KeyPool::from_keys(vec![KEY_1.into(), KEY_2.into()])
    }

    #[test]
    fn rotate_keeps_base_url_and_config_headers() {
        let pool = two_key_pool();
        let mut auth = test_bearer(pool.current());
        auth.base_url = Some(GATEWAY_URL.into());
        auth.apply_config_headers(TEST_SLUG, &config_headers(&[(GATEWAY_HEADER, GATEWAY_ID)]))
            .unwrap();

        let auth = Mutex::new(auth);
        assert!(KeyRotation::new(&pool, &auth, KeyHeader::Bearer).rotate());

        let auth = auth.lock().unwrap();
        assert_eq!(auth.base_url.as_deref(), Some(GATEWAY_URL));
        assert_eq!(
            header_value(&auth, AUTHORIZATION_HEADER).as_deref(),
            Some(SECOND_BEARER)
        );
        assert_eq!(
            header_value(&auth, GATEWAY_HEADER).as_deref(),
            Some(GATEWAY_ID)
        );
    }

    #[test]
    fn rotate_keeps_a_configured_auth_header() {
        let pool = two_key_pool();
        let mut auth = test_bearer(pool.current());
        auth.apply_config_headers(
            TEST_SLUG,
            &config_headers(&[("Authorization", GATEWAY_CRED)]),
        )
        .unwrap();

        let auth = Mutex::new(auth);
        assert!(KeyRotation::new(&pool, &auth, KeyHeader::Bearer).rotate());

        // The gateway credential replaced the built-in bearer, so rotating the
        // key must not put `Bearer sk-2` back and lock the user out.
        let auth = auth.lock().unwrap();
        assert_eq!(auth.header_list().len(), 1);
        assert_eq!(
            header_value(&auth, AUTHORIZATION_HEADER).as_deref(),
            Some(GATEWAY_CRED)
        );
    }

    #[test_case(KeyHeader::Bearer, AUTHORIZATION_HEADER, SECOND_BEARER ; "bearer")]
    #[test_case(KeyHeader::Raw(RAW_KEY_HEADER), RAW_KEY_HEADER, KEY_2  ; "raw")]
    fn rotate_advances_the_key_and_rewrites_only_its_header(
        header: KeyHeader,
        name: &str,
        expected: &str,
    ) {
        let pool = two_key_pool();
        let auth = Mutex::new(ResolvedAuth::for_test(
            None,
            vec![
                (name.into(), header.value(pool.current())),
                (TRACE_HEADER.into(), TRACE_ID.into()),
            ],
        ));

        assert!(KeyRotation::new(&pool, &auth, header).rotate());

        assert_eq!(pool.current(), KEY_2);
        let auth = auth.lock().unwrap();
        assert_eq!(header_value(&auth, name).as_deref(), Some(expected));
        assert_eq!(header_value(&auth, TRACE_HEADER).as_deref(), Some(TRACE_ID));
    }

    #[test]
    fn a_single_key_pool_has_nowhere_to_rotate_to() {
        let pool = KeyPool::from_keys(vec![KEY_1.into()]);
        let auth = Mutex::new(test_bearer(KEY_1));

        assert!(!KeyRotation::new(&pool, &auth, KeyHeader::Bearer).rotate());
        assert_eq!(pool.current(), KEY_1);
    }
}
