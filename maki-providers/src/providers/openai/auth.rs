use std::env;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use maki_storage::StateDir;
use maki_storage::auth::{OAuthTokens, delete_tokens, load_tokens, now_millis, save_tokens};
use reqwest::Client;
use serde::Deserialize;
use tokio::time::sleep;
use tracing::{debug, error};

use crate::AgentError;
use crate::providers::managed_auth::OAuthFlow;
use crate::providers::oauth_loopback::{
    self, LoginMethod, LoginPage, LoginUi, Loopback, TerminalUi,
};
use crate::providers::{ResolvedAuth, client_builder, status_and_text, urlenc};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const PROVIDER: &str = super::SLUG;
const DISPLAY_NAME: &str = "OpenAI";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const DEVICE_CODE_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/usercode";
const DEVICE_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
const OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const DEVICE_AUTH_URL: &str = "https://auth.openai.com/codex/device";
const DEVICE_REDIRECT_URI: &str = "https://auth.openai.com/deviceauth/callback";
// Registered on the OpenAI client, so the port is not ours to choose.
const REDIRECT_PORT: u16 = 1455;
const REDIRECT_PATH: &str = "/auth/callback";
const SCOPE: &str = "openid profile email offline_access";
const POLL_SAFETY_MARGIN: Duration = Duration::from_secs(3);
const TOKEN_EXCHANGE_TIMEOUT: Duration = Duration::from_secs(30);
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const POLL_TIMEOUT: Duration = Duration::from_secs(300);
const AUTHENTICATED: &str = "Authenticated successfully.";
const WAITING: &str = "Waiting for authorization...";

#[derive(Deserialize)]
struct DeviceCodeResponse {
    device_auth_id: String,
    user_code: String,
    interval: String,
}

#[derive(Deserialize)]
struct DeviceTokenResponse {
    authorization_code: String,
    code_verifier: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    refresh_token: String,
    #[serde(default)]
    id_token: Option<String>,
    expires_in: Option<u64>,
}

fn http_client(timeout: Duration) -> Result<Client, AgentError> {
    client_builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .build()
        .map_err(|e| AgentError::Config {
            message: format!("http client: {e}"),
        })
}

fn extract_account_id(token: &str) -> Option<String> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let payload = URL_SAFE_NO_PAD.decode(parts[1]).ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&payload).ok()?;

    claims
        .get("chatgpt_account_id")
        .and_then(|v| v.as_str())
        .or_else(|| {
            claims
                .pointer("/https:~1~1api.openai.com~1auth/chatgpt_account_id")
                .and_then(|v| v.as_str())
        })
        .or_else(|| {
            claims
                .get("organizations")
                .and_then(|v| v.as_array())
                .and_then(|arr| arr.first())
                .and_then(|org| org.get("id"))
                .and_then(|v| v.as_str())
        })
        .map(String::from)
}

fn extract_account_id_from_tokens(resp: &TokenResponse) -> Option<String> {
    if let Some(id_token) = &resp.id_token
        && let Some(id) = extract_account_id(id_token)
    {
        return Some(id);
    }
    extract_account_id(&resp.access_token)
}

async fn request_device_code() -> Result<DeviceCodeResponse, AgentError> {
    let client = http_client(TOKEN_EXCHANGE_TIMEOUT)?;
    let body = serde_json::json!({"client_id": CLIENT_ID});
    let json_body = serde_json::to_vec(&body)?;

    let request = client
        .post(DEVICE_CODE_URL)
        .header("content-type", "application/json")
        .body(json_body)
        .build()?;

    let (status, body_text) =
        status_and_text(&client, request)
            .await
            .map_err(|e| AgentError::Config {
                message: format!("device code request: {e}"),
            })?;

    if status != 200 {
        return Err(AgentError::Config {
            message: format!("device code request failed: {body_text}"),
        });
    }

    serde_json::from_str(&body_text).map_err(Into::into)
}

async fn poll_device_token(device: &DeviceCodeResponse) -> Result<DeviceTokenResponse, AgentError> {
    let client = http_client(POLL_TIMEOUT)?;
    let interval_secs = device.interval.parse::<u64>().unwrap_or(5).max(1);
    let poll_interval = Duration::from_secs(interval_secs) + POLL_SAFETY_MARGIN;
    let deadline = std::time::Instant::now() + POLL_TIMEOUT;

    let body = serde_json::json!({
        "device_auth_id": device.device_auth_id,
        "user_code": device.user_code,
    });
    let json_body = serde_json::to_vec(&body)?;

    loop {
        if std::time::Instant::now() > deadline {
            return Err(AgentError::Config {
                message: "device authorization timed out".into(),
            });
        }

        sleep(poll_interval).await;

        let request = client
            .post(DEVICE_TOKEN_URL)
            .header("content-type", "application/json")
            .body(json_body.clone())
            .build()?;

        let (status, body_text) =
            status_and_text(&client, request)
                .await
                .map_err(|e| AgentError::Config {
                    message: format!("device token poll: {e}"),
                })?;

        if status == 200 {
            return serde_json::from_str(&body_text).map_err(Into::into);
        }

        if status != 403 && status != 404 {
            return Err(AgentError::Config {
                message: format!("device token poll failed ({status}): {body_text}"),
            });
        }
    }
}

async fn exchange_authorization_code(
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<TokenResponse, AgentError> {
    let client = http_client(TOKEN_EXCHANGE_TIMEOUT)?;

    let form_body = format!(
        "grant_type=authorization_code\
         &code={}\
         &redirect_uri={}\
         &client_id={}\
         &code_verifier={}",
        urlenc(code),
        urlenc(redirect_uri),
        urlenc(CLIENT_ID),
        urlenc(verifier),
    );

    let request = client
        .post(OAUTH_TOKEN_URL)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form_body)
        .build()?;

    let (status, body_text) =
        status_and_text(&client, request)
            .await
            .map_err(|e| AgentError::Config {
                message: format!("token exchange: {e}"),
            })?;

    if status != 200 {
        return Err(AgentError::Config {
            message: format!("token exchange failed: {body_text}"),
        });
    }

    serde_json::from_str(&body_text).map_err(Into::into)
}

fn redirect_uri() -> String {
    format!("http://localhost:{REDIRECT_PORT}{REDIRECT_PATH}")
}

fn authorization_url(redirect_uri: &str, challenge: &str, state: &str) -> String {
    format!(
        "{AUTHORIZE_URL}?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={}&id_token_add_organizations=true&codex_cli_simplified_flow=true&originator=maki",
        urlenc(CLIENT_ID),
        urlenc(redirect_uri),
        urlenc(SCOPE),
        urlenc(challenge),
        urlenc(state),
    )
}

fn into_oauth_tokens(resp: TokenResponse) -> OAuthTokens {
    let account_id = extract_account_id_from_tokens(&resp);
    let expires = now_millis() + resp.expires_in.unwrap_or(3600) * 1000;
    OAuthTokens {
        access: resp.access_token,
        refresh: resp.refresh_token,
        expires,
        account_id,
    }
}

pub(crate) static OAUTH_FLOW: OAuthFlow = OAuthFlow {
    provider: PROVIDER,
    refresh_tokens: |tokens| Box::pin(refresh_tokens(tokens)),
    build_resolved: build_oauth_resolved,
    resolve,
    on_dead_tokens: || {},
};

pub(crate) async fn refresh_tokens(tokens: &OAuthTokens) -> Result<OAuthTokens, AgentError> {
    let expired = tokens.is_expired();
    debug!(expired, "refreshing OpenAI OAuth tokens");

    let client = http_client(TOKEN_EXCHANGE_TIMEOUT)?;
    let form_body = format!(
        "grant_type=refresh_token&refresh_token={}&client_id={}",
        urlenc(&tokens.refresh),
        urlenc(CLIENT_ID),
    );

    let request = client
        .post(OAUTH_TOKEN_URL)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form_body)
        .build()?;

    // A transport error, not `Config`: only the token endpoint's answer may clear the tokens.
    let (status, body_text) = status_and_text(&client, request).await?;

    if status != 200 {
        return Err(AgentError::api(
            status,
            format!("OpenAI token refresh failed: {body_text}"),
        ));
    }

    let token_resp: TokenResponse = serde_json::from_str(&body_text)?;
    Ok(into_oauth_tokens(token_resp))
}

pub(crate) const CODING_PLAN_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";

pub(crate) fn build_oauth_resolved(tokens: &OAuthTokens) -> Result<ResolvedAuth, AgentError> {
    ResolvedAuth::bearer(PROVIDER, &tokens.access)
}

pub(crate) fn build_coding_plan_resolved(tokens: &OAuthTokens) -> Result<ResolvedAuth, AgentError> {
    let mut headers = vec![("authorization".into(), format!("Bearer {}", tokens.access))];
    if let Some(account_id) = &tokens.account_id {
        headers.push(("chatgpt-account-id".into(), account_id.clone()));
    }
    Ok(ResolvedAuth::new(PROVIDER, headers)?.with_base_url(Some(CODING_PLAN_BASE_URL.into())))
}

pub fn resolve(dir: &StateDir) -> Result<(ResolvedAuth, Option<OAuthTokens>), AgentError> {
    if let Some(tokens) = load_tokens(dir, PROVIDER) {
        debug!("using OpenAI OAuth authentication");
        return Ok((build_oauth_resolved(&tokens)?, Some(tokens)));
    }

    if let Ok(key) = env::var("OPENAI_API_KEY") {
        debug!("using OpenAI API key authentication");
        return Ok((ResolvedAuth::bearer(PROVIDER, &key)?, None));
    }

    if let Some(creds) = maki_storage::auth::load_provider_credentials(dir, PROVIDER) {
        debug!("using OpenAI saved API key");
        return Ok((ResolvedAuth::bearer(PROVIDER, &creds.api_key)?, None));
    }

    Err(AgentError::Config {
        message: "not authenticated, run `maki auth login openai` or set OPENAI_API_KEY".into(),
    })
}

pub async fn login(dir: &StateDir) -> Result<(), AgentError> {
    login_with(dir, &TerminalUi).await
}

/// Signs in through `ui`, whose site picks the method, and saves the
/// tokens in `dir`.
pub async fn login_with(dir: &StateDir, ui: &dyn LoginUi) -> Result<(), AgentError> {
    let method = oauth_loopback::select_login_method(DISPLAY_NAME, ui.site()).await?;
    let token_response = match method {
        LoginMethod::Browser => browser_login(ui).await?,
        LoginMethod::Device => device_login(ui).await?,
    };
    let tokens = into_oauth_tokens(token_response);
    save_tokens(dir, PROVIDER, &tokens)?;
    ui.say(AUTHENTICATED);
    Ok(())
}

async fn device_login(ui: &dyn LoginUi) -> Result<TokenResponse, AgentError> {
    let device = request_device_code().await?;
    ui.show(LoginPage {
        url: DEVICE_AUTH_URL.into(),
        code: Some(device.user_code.clone()),
        paste: false,
    });
    ui.say(WAITING);
    let device_token = poll_device_token(&device).await.map_err(|e| {
        error!(error = %e, "OpenAI device authorization failed");
        e
    })?;
    exchange_authorization_code(
        &device_token.authorization_code,
        &device_token.code_verifier,
        DEVICE_REDIRECT_URI,
    )
    .await
}

async fn browser_login(ui: &dyn LoginUi) -> Result<TokenResponse, AgentError> {
    let (verifier, challenge) = oauth_loopback::pkce_pair()?;
    let state = oauth_loopback::random_token()?;
    let server = Loopback {
        port: REDIRECT_PORT,
        fallback_to_ephemeral: false,
        path: REDIRECT_PATH,
        timeout: CALLBACK_TIMEOUT,
        paste_fallback: false,
    }
    .bind()?;

    let redirect_uri = redirect_uri();
    ui.show(LoginPage {
        url: authorization_url(&redirect_uri, &challenge, &state),
        code: None,
        paste: false,
    });
    ui.say(&format!(
        "Waiting for OpenAI OAuth callback on {redirect_uri}..."
    ));

    let callback = server.wait(&state, ui).await.map_err(|e| {
        error!(error = %e, "OpenAI browser authorization failed");
        e
    })?;
    if let Some(error) = callback.error {
        return Err(AgentError::Config {
            message: format!("OpenAI authorization failed: {error}"),
        });
    }
    let code = callback.code.ok_or_else(|| AgentError::Config {
        message: "OpenAI authorization failed: no authorization code returned".into(),
    })?;

    exchange_authorization_code(&code, &verifier, &redirect_uri)
        .await
        .map_err(|e| {
            error!(error = %e, "OpenAI token exchange failed");
            e
        })
}

pub fn logout(dir: &StateDir) -> Result<(), AgentError> {
    if forget(dir)? {
        println!("Logged out of OpenAI.");
    } else {
        println!("Not currently logged in to OpenAI.");
    }
    Ok(())
}

/// Drops the OAuth tokens, `false` when there were none.
pub fn forget(dir: &StateDir) -> Result<bool, AgentError> {
    Ok(delete_tokens(dir, PROVIDER)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::oauth_loopback::LoginSite;

    /// A local site's method depends on how this machine is reached, see
    /// `oauth_loopback`'s own test.
    #[tokio::test]
    async fn a_remote_openai_login_is_a_device_flow() {
        let method = oauth_loopback::select_login_method(DISPLAY_NAME, LoginSite::Remote)
            .await
            .unwrap();
        assert_eq!(method, LoginMethod::Device);
    }

    #[test]
    fn extract_account_id_from_jwt() {
        let header = URL_SAFE_NO_PAD.encode(b"{}");
        let payload = URL_SAFE_NO_PAD.encode(
            serde_json::json!({"chatgpt_account_id": "acct_123"})
                .to_string()
                .as_bytes(),
        );
        let token = format!("{header}.{payload}.sig");
        assert_eq!(extract_account_id(&token).as_deref(), Some("acct_123"));

        assert_eq!(extract_account_id("not.a.jwt"), None);
        assert_eq!(extract_account_id("invalid"), None);
    }

    #[test]
    fn authorization_uses_the_registered_loopback_redirect() {
        let url = authorization_url(&redirect_uri(), "challenge", "state");
        assert!(url.starts_with(AUTHORIZE_URL));
        assert!(url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback"));
        assert!(url.contains("code_challenge=challenge&code_challenge_method=S256"));
        assert!(url.contains("state=state"));
        assert!(!url.contains("device"));
    }
}
