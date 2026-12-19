//! `auth/login` and `auth/logout`, on the host's login API (decision 9).
//! The credentials stay on the host. The client is sent the page as a URL
//! elicitation scoped to its `auth/login` request, and told once the login
//! is over with `elicitation/complete`. A maki client pastes through
//! `_sh.maki/auth/code`, so nothing the user types back ever sits in a
//! form.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agent_client_protocol_schema::v1::Error as AcpError;
use agent_client_protocol_schema::v2::{
    AGENT_METHOD_NAMES, AuthMethod, AuthMethodAgent, CLIENT_METHOD_NAMES,
    CompleteElicitationNotification, ElicitationRequestScope, LoginAuthRequest, LoginAuthResponse,
    LogoutAuthResponse, RequestId,
};
use futures::channel::mpsc::UnboundedSender;
use maki_protocol::{
    ApiError, HostInfo, ListFilter, LoginFlow, LoginRequest, LoginSite, RejectCode, SessionApi,
};
use serde_json::Value;
use tokio::sync::oneshot;
use tokio_util::task::AbortOnDropHandle;

use crate::connection::{Connection, METHOD_NOT_FOUND, Responder, RpcError, lock};
use crate::elicitation;
use crate::front::{api_error, invalid_params, parse};
use crate::pump::{command_key, encode, rpc_error};
use crate::v2::codec::Peer;
use crate::v2::translate;

pub(super) const AUTH_LOGIN: &str = AGENT_METHOD_NAMES.auth_login;
pub(super) const AUTH_LOGOUT: &str = AGENT_METHOD_NAMES.auth_logout;
const ELICITATION_CREATE: &str = CLIENT_METHOD_NAMES.elicitation_create;
const ELICITATION_COMPLETE: &str = CLIENT_METHOD_NAMES.elicitation_complete;
const NOT_OFFERED: &str = "not an auth method this agent offered";
const DECLINED: &str = "the sign-in page was declined";
const NO_PAGE: &str = "no sign-in page of this connection reads a paste under this id";
const NO_REQUEST_ID: &str = "a request with no id";
/// Where a maki client's `auth/logout` names the provider.
const PROVIDER_META: &str = "/_meta/sh.maki~1provider";

/// What `initialize` offers: the host's logins, to a client that can open
/// their pages.
pub(super) fn auth_methods(host: &HostInfo, opens_pages: bool) -> Vec<AuthMethod> {
    if !opens_pages {
        return Vec::new();
    }
    host.logins
        .iter()
        .map(|login| AuthMethod::Agent(AuthMethodAgent::new(login.id.clone(), login.name.clone())))
        .collect()
}

/// The sign-in pages of this connection that read pastes, by elicitation
/// id, for `_sh.maki/auth/code`.
#[derive(Clone, Default)]
pub(super) struct Pages(Arc<Mutex<HashMap<String, UnboundedSender<String>>>>);

impl Pages {
    pub(super) fn paste(&self, elicitation: &str, code: String) -> Result<(), RpcError> {
        let unread = || invalid_params(&format!("{NO_PAGE}: {elicitation}"));
        let pages = lock(&self.0);
        let page = pages.get(elicitation).ok_or_else(unread)?;
        page.unbounded_send(code).map_err(|_| unread())
    }

    fn open(&self, elicitation: &str, paste: UnboundedSender<String>) -> OpenPage {
        lock(&self.0).insert(elicitation.to_owned(), paste);
        OpenPage {
            pages: self.clone(),
            elicitation: elicitation.to_owned(),
        }
    }
}

/// Takes the page off [`Pages`] once its login is over or given up.
struct OpenPage {
    pages: Pages,
    elicitation: String,
}

impl Drop for OpenPage {
    fn drop(&mut self) {
        lock(&self.pages.0).remove(&self.elicitation);
    }
}

/// The folder whose plugins sign in, as the connection's sessions name it.
pub(super) enum LoginFolder {
    /// The one every session of the connection runs in, `None` when they
    /// run in several.
    Shared(Option<PathBuf>),
    /// No session yet: the folder this process started in.
    Launch(PathBuf),
}

/// What every login of one connection shares.
#[derive(Clone)]
pub(super) struct Logins {
    host: Arc<dyn SessionApi>,
    conn: Connection,
    pub(super) pages: Pages,
    /// Where the client sits, as the transport tells.
    site: LoginSite,
    /// The providers this connection signed in to, which a plain client's
    /// `auth/logout` signs out of.
    signed_in: Arc<Mutex<HashSet<String>>>,
}

impl Logins {
    pub(super) fn new(host: Arc<dyn SessionApi>, conn: Connection, site: LoginSite) -> Self {
        Self {
            host,
            conn,
            pages: Pages::default(),
            site,
            signed_in: Arc::default(),
        }
    }

    /// Runs one `auth/login` off the dispatch loop, which a login may hold
    /// for minutes. A `$/cancel_request`, or the connection's end, gives it
    /// up. `None` when it was answered at once.
    pub(super) fn login(
        &self,
        params: Value,
        opens_pages: bool,
        folder: LoginFolder,
        responder: Responder,
    ) -> Option<AbortOnDropHandle<()>> {
        let (provider, scope) = match self.request(params, opens_pages, &responder) {
            Ok(started) => started,
            Err(e) => {
                responder.respond(Err(e));
                return None;
            }
        };
        let (cancel, cancelled) = oneshot::channel();
        responder.on_cancel(move || {
            let _ = cancel.send(());
        });
        let logins = self.clone();
        Some(AbortOnDropHandle::new(tokio::spawn(async move {
            let answer = tokio::select! {
                Ok(()) = cancelled => return,
                answer = logins.sign_in(provider, folder, scope) => answer,
            };
            responder.respond(answer);
        })))
    }

    /// Only a method `initialize` offered.
    fn request(
        &self,
        params: Value,
        opens_pages: bool,
        responder: &Responder,
    ) -> Result<(String, RequestId), RpcError> {
        if !opens_pages {
            return Err(RpcError::new(METHOD_NOT_FOUND, AUTH_LOGIN));
        }
        let request: LoginAuthRequest = parse(params)?;
        let provider = request.method_id.0.to_string();
        if !self
            .host
            .info()
            .logins
            .iter()
            .any(|login| login.id == provider)
        {
            return Err(invalid_params(&format!("{NOT_OFFERED}: {provider}")));
        }
        let id = responder
            .id()
            .cloned()
            .ok_or_else(|| RpcError::internal(NO_REQUEST_ID))?;
        let scope = serde_json::from_value(id).map_err(|e| RpcError::internal(e.to_string()))?;
        Ok((provider, scope))
    }

    async fn sign_in(
        &self,
        provider: String,
        folder: LoginFolder,
        scope: RequestId,
    ) -> Result<Value, RpcError> {
        let request = LoginRequest {
            provider: provider.clone(),
            cwd: self.folder(folder).await,
        };
        let flow = self
            .host
            .login(request, self.site)
            .await
            .map_err(|e| login_error(&e, &self.host.info()))?;
        self.see_through(flow, &provider, scope).await?;
        lock(&self.signed_in).insert(provider);
        encode(LoginAuthResponse::new())
    }

    /// The launch folder only while a session runs there. Naming it would
    /// otherwise make `maki serve` start a worker in whatever folder the
    /// editor started in, and refuse a provider that worker lacks. With
    /// `None` the host picks the one folder that offers the provider.
    async fn folder(&self, folder: LoginFolder) -> Option<PathBuf> {
        let launch = match folder {
            LoginFolder::Shared(cwd) => return cwd,
            LoginFolder::Launch(launch) => launch,
        };
        let filter = ListFilter {
            cwd: Some(launch.clone()),
            live_only: true,
        };
        let listed = self.host.list(filter).await;
        listed
            .is_ok_and(|sessions| !sessions.is_empty())
            .then_some(launch)
    }

    /// A page the client declines gives the login up. One the user got
    /// through before the client answered ends the login all the same.
    async fn see_through(
        &self,
        flow: LoginFlow,
        provider: &str,
        scope: RequestId,
    ) -> Result<(), RpcError> {
        let LoginFlow {
            page,
            paste,
            mut done,
        } = flow;
        let Some(page) = page else {
            return done.await.map_err(|e| login_error(&e, &self.host.info()));
        };
        let elicitation = command_key().0;
        let _open = page.paste.then(|| self.pages.open(&elicitation, paste));
        let ask = translate::sign_in(
            ElicitationRequestScope::new(scope),
            &elicitation,
            provider,
            &page.url,
            page.code.as_deref(),
        );
        let mut asked = self.conn.request(ELICITATION_CREATE, encode(ask)?);
        let ended = tokio::select! {
            answer = &mut asked => {
                if !elicitation::accepted(answer.ok()) {
                    let declined = Value::String(DECLINED.into());
                    return Err(rpc_error(AcpError::auth_required().data(declined)));
                }
                done.await
            }
            ended = &mut done => ended,
        };
        let complete = CompleteElicitationNotification::new(elicitation);
        self.conn.notify(ELICITATION_COMPLETE, encode(complete)?);
        ended.map_err(|e| login_error(&e, &self.host.info()))
    }

    /// v2 names no provider to sign out of, so a maki client names one in
    /// `_meta`. Otherwise only what this connection signed in to goes.
    pub(super) async fn logout(
        &self,
        params: &Value,
        opens_pages: bool,
        peer: Peer,
    ) -> Result<Value, RpcError> {
        if !opens_pages {
            return Err(RpcError::new(METHOD_NOT_FOUND, AUTH_LOGOUT));
        }
        let named = match peer {
            Peer::Maki => params.pointer(PROVIDER_META).and_then(Value::as_str),
            Peer::Plain => None,
        };
        let providers: Vec<String> = match named {
            Some(provider) => vec![provider.to_owned()],
            None => lock(&self.signed_in).iter().cloned().collect(),
        };
        for provider in providers {
            self.host
                .logout(&provider)
                .await
                .map_err(|e| api_error(&e, &self.host.info()))?;
            lock(&self.signed_in).remove(&provider);
        }
        encode(LogoutAuthResponse::new())
    }
}

/// A login the provider refused leaves the client signed out, which ACP
/// says as auth required.
fn login_error(error: &ApiError, host: &HostInfo) -> RpcError {
    match error {
        ApiError::Rejected {
            code: RejectCode::LoginFailed,
            message,
        } => rpc_error(AcpError::auth_required().data(Value::String(message.clone()))),
        ApiError::Rejected {
            code: RejectCode::LoginInProgress,
            message,
        } => invalid_params(message),
        other => api_error(other, host),
    }
}
