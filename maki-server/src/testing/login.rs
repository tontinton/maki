use std::sync::Arc;

use async_trait::async_trait;
use maki_protocol::{ApiError, LoginProvider, RejectCode};
use maki_providers::{LoginPage, LoginSite, LoginUi};

use crate::services::login::Logins;

/// Shows [`LOGIN_URL`], with [`LOGIN_CODE`] for a remote client as a device
/// flow does, and signs in once [`LOGIN_PASTE`] is pasted.
pub const LOGIN_PROVIDER: &str = "scripted";
/// Signs in at once, needing nobody.
pub const SIGNED_IN_PROVIDER: &str = "signed-in";
pub const LOGIN_URL: &str = "https://login.example.com/device";
pub const LOGIN_CODE: &str = "ABCD-1234";
pub const LOGIN_PASTE: &str = "pasted-redirect";
pub const WRONG_PASTE: &str = "the provider refused what was pasted";

pub struct ScriptedLogins;

#[async_trait]
impl Logins for ScriptedLogins {
    fn providers(&self) -> Vec<LoginProvider> {
        [LOGIN_PROVIDER, SIGNED_IN_PROVIDER]
            .into_iter()
            .map(|id| LoginProvider {
                id: id.into(),
                name: id.into(),
            })
            .collect()
    }

    async fn login(&self, provider: &str, ui: Arc<dyn LoginUi>) -> Result<(), ApiError> {
        if provider == SIGNED_IN_PROVIDER {
            return Ok(());
        }
        ui.show(LoginPage {
            url: LOGIN_URL.into(),
            start: None,
            code: (ui.site() == LoginSite::Remote).then(|| LOGIN_CODE.into()),
            paste: true,
        });
        match ui.paste().await.as_deref() {
            Some(LOGIN_PASTE) => Ok(()),
            _ => Err(ApiError::Rejected {
                code: RejectCode::LoginFailed,
                message: WRONG_PASTE.into(),
            }),
        }
    }

    async fn logout(&self, _provider: &str) -> Result<(), ApiError> {
        Ok(())
    }
}
