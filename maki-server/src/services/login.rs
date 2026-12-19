//! Signing users in to providers on the host, which keeps the credentials
//! (decision 9). The frontend only shows the page, and passes on what the
//! user pastes.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedReceiver, unbounded};
use futures::future::{BoxFuture, ready};
use maki_protocol::{
    ApiError, LoginFlow, LoginPage, LoginProvider, LoginRequest, LoginSite, RejectCode,
};
use maki_providers::{
    AgentError, LoginPage as ProviderPage, LoginSite as ProviderSite, LoginUi, openai_auth,
    xai_auth,
};
use maki_storage::StateDir;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::oneshot;
use tracing::debug;

const OPENAI: &str = "openai";
const OPENAI_NAME: &str = "OpenAI";
const XAI: &str = "xai";
const XAI_NAME: &str = "xAI";
const NO_LOGIN: &str = "no login for this provider";
const IN_PROGRESS: &str = "a login to this provider is already running";

/// The providers a host signs users in to.
#[async_trait]
pub trait Logins: Send + Sync {
    fn providers(&self) -> Vec<LoginProvider>;
    /// Runs the whole login to `provider`, reaching the user through `ui`.
    async fn login(&self, provider: &str, ui: &dyn LoginUi) -> Result<(), ApiError>;
    async fn logout(&self, provider: &str) -> Result<(), ApiError>;
}

/// The built-in OAuth providers. A plugin provider's login talks to a
/// terminal, so it stays with `maki auth login`.
pub struct OAuthLogins {
    storage: StateDir,
}

impl OAuthLogins {
    pub fn new(storage: StateDir) -> Self {
        Self { storage }
    }
}

#[async_trait]
impl Logins for OAuthLogins {
    fn providers(&self) -> Vec<LoginProvider> {
        [(OPENAI, OPENAI_NAME), (XAI, XAI_NAME)]
            .into_iter()
            .map(|(id, name)| LoginProvider {
                id: id.into(),
                name: name.into(),
            })
            .collect()
    }

    async fn login(&self, provider: &str, ui: &dyn LoginUi) -> Result<(), ApiError> {
        let signed_in = match provider {
            OPENAI => openai_auth::login_with(&self.storage, ui).await,
            XAI => xai_auth::login_with(&self.storage, ui).await,
            _ => return Err(no_login(provider)),
        };
        signed_in.map_err(|e| login_failed(&e))
    }

    async fn logout(&self, provider: &str) -> Result<(), ApiError> {
        let forgot = match provider {
            OPENAI => openai_auth::forget(&self.storage),
            XAI => xai_auth::forget(&self.storage),
            _ => return Err(no_login(provider)),
        };
        forgot.map(drop).map_err(|e| ApiError::Internal {
            message: e.to_string(),
        })
    }
}

/// The host's logins, at most one running per provider, so no client can
/// flood a provider or hold its callback port.
pub struct HostLogins {
    logins: Arc<dyn Logins>,
    running: Arc<Mutex<HashSet<String>>>,
}

impl HostLogins {
    pub fn new(logins: Arc<dyn Logins>) -> Self {
        Self {
            logins,
            running: Arc::default(),
        }
    }

    pub fn providers(&self) -> Vec<LoginProvider> {
        self.logins.providers()
    }

    /// Answers once the user has a page to go to, or once the login ended
    /// when it needed nobody.
    pub async fn start(&self, req: LoginRequest, site: LoginSite) -> Result<LoginFlow, ApiError> {
        let LoginRequest { provider } = req;
        if !self
            .providers()
            .iter()
            .any(|offered| offered.id == provider)
        {
            return Err(no_login(&provider));
        }
        let claim = self.claim(&provider)?;
        let (paste, pasted) = unbounded();
        let (shown, page) = oneshot::channel();
        let ui = ClientUi {
            provider: provider.clone(),
            site: provider_site(site),
            shown: Mutex::new(Some(shown)),
            pasted: AsyncMutex::new(pasted),
        };
        let logins = Arc::clone(&self.logins);
        let mut done: BoxFuture<'static, Result<(), ApiError>> = Box::pin(async move {
            let _claim = claim;
            logins.login(&provider, &ui).await
        });
        let page = tokio::select! {
            biased;
            ended = &mut done => {
                return Ok(LoginFlow {
                    page: None,
                    paste,
                    done: Box::pin(ready(ended)),
                });
            }
            page = page => page.ok(),
        };
        Ok(LoginFlow { page, paste, done })
    }

    pub async fn logout(&self, provider: &str) -> Result<(), ApiError> {
        self.logins.logout(provider).await
    }

    fn claim(&self, provider: &str) -> Result<Claim, ApiError> {
        if !lock(&self.running).insert(provider.to_owned()) {
            return Err(in_progress(provider));
        }
        Ok(Claim {
            running: Arc::clone(&self.running),
            provider: provider.to_owned(),
        })
    }
}

/// Frees the provider for the next login once this one ends or is given up.
struct Claim {
    running: Arc<Mutex<HashSet<String>>>,
    provider: String,
}

impl Drop for Claim {
    fn drop(&mut self) {
        lock(&self.running).remove(&self.provider);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn provider_site(site: LoginSite) -> ProviderSite {
    match site {
        LoginSite::Local => ProviderSite::Local,
        LoginSite::Remote => ProviderSite::Remote,
    }
}

/// A client reached through its frontend: the page goes back once, the
/// pastes come in, and progress is only logged.
struct ClientUi {
    provider: String,
    site: ProviderSite,
    shown: Mutex<Option<oneshot::Sender<LoginPage>>>,
    pasted: AsyncMutex<UnboundedReceiver<String>>,
}

impl LoginUi for ClientUi {
    fn site(&self) -> ProviderSite {
        self.site
    }

    fn show(&self, page: ProviderPage) {
        let Some(shown) = lock(&self.shown).take() else {
            debug!(provider = %self.provider, "a login showed a second page, which nobody sees");
            return;
        };
        let _ = shown.send(LoginPage {
            url: page.url,
            code: page.code,
            paste: page.paste,
        });
    }

    fn say(&self, text: &str) {
        debug!(text, "login progress");
    }

    fn paste(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(async { self.pasted.lock().await.next().await })
    }
}

fn no_login(provider: &str) -> ApiError {
    ApiError::Rejected {
        code: RejectCode::InvalidValue,
        message: format!("{NO_LOGIN}: {provider}"),
    }
}

fn in_progress(provider: &str) -> ApiError {
    ApiError::Rejected {
        code: RejectCode::LoginInProgress,
        message: format!("{IN_PROGRESS}: {provider}"),
    }
}

fn login_failed(error: &AgentError) -> ApiError {
    ApiError::Rejected {
        code: RejectCode::LoginFailed,
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;
    use crate::testing::{
        LOGIN_CODE, LOGIN_PASTE, LOGIN_PROVIDER, LOGIN_URL, SIGNED_IN_PROVIDER, ScriptedLogins,
        WRONG_PASTE,
    };

    const OTHER: &str = "other";

    fn logins() -> HostLogins {
        HostLogins::new(Arc::new(ScriptedLogins))
    }

    fn request(provider: &str) -> LoginRequest {
        LoginRequest {
            provider: provider.into(),
        }
    }

    #[test_case(LoginSite::Remote, LOGIN_PASTE, Some(LOGIN_CODE), Ok(()) ; "remote_gets_a_device_code")]
    #[test_case(LoginSite::Remote, OTHER, Some(LOGIN_CODE), Err(ApiError::Rejected { code: RejectCode::LoginFailed, message: WRONG_PASTE.into() }) ; "wrong_paste")]
    #[test_case(LoginSite::Local, LOGIN_PASTE, None, Ok(()) ; "local_gets_the_browser_page")]
    #[tokio::test]
    async fn a_login_answers_with_its_page_and_ends_on_the_paste(
        site: LoginSite,
        pasted: &str,
        code: Option<&str>,
        expected: Result<(), ApiError>,
    ) {
        let flow = logins().start(request(LOGIN_PROVIDER), site).await.unwrap();

        let page = LoginPage {
            url: LOGIN_URL.into(),
            code: code.map(str::to_owned),
            paste: true,
        };
        assert_eq!(flow.page, Some(page));
        flow.paste.unbounded_send(pasted.into()).unwrap();
        assert_eq!(flow.done.await, expected);
    }

    #[tokio::test]
    async fn a_login_that_needed_nobody_answers_once_over() {
        let flow = logins()
            .start(request(SIGNED_IN_PROVIDER), LoginSite::Remote)
            .await
            .unwrap();

        assert_eq!(flow.page, None);
        assert_eq!(flow.done.await, Ok(()));
    }

    #[tokio::test]
    async fn a_provider_not_offered_is_refused_before_anything_runs() {
        let refused = logins()
            .start(request(OTHER), LoginSite::Remote)
            .await
            .err();
        assert_eq!(refused, Some(no_login(OTHER)));
    }

    #[tokio::test]
    async fn a_provider_takes_one_login_at_a_time() {
        let logins = logins();
        let start = || logins.start(request(LOGIN_PROVIDER), LoginSite::Remote);

        let first = start().await.unwrap();
        let second = start().await.err();
        drop(first);
        let after = start().await;

        assert_eq!(second, Some(in_progress(LOGIN_PROVIDER)));
        assert!(after.is_ok());
    }
}
