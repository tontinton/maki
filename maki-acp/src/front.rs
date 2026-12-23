//! What the frontends of every ACP version share: how a client connection's
//! messages split between the relay and the version's dispatch loop, how
//! the host's refusals read on the wire, and how serving winds down. And
//! which frontend a connection gets: a maki peer the native wire, everyone
//! else ACP.

use std::fmt::Display;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, Weak};

use agent_client_protocol_schema::v1::{Error as AcpError, SessionId as AcpSessionId};
use futures::future::join_all;
use maki_protocol::{
    ApiError, BackgroundMode, ExcludedTools, HostInfo, Policy, QuestionMode, RejectCode,
    SessionApi, SubscriptionId,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;

use crate::connection::{Handler, INVALID_PARAMS, Notification, Request, RpcError, lock};
use crate::native;
use crate::pump::rpc_error;
use crate::router::{ClientHandler, Owner, Router};

/// Named so in every ACP version.
pub(crate) const INITIALIZE: &str = "initialize";
pub(crate) const SESSION_LIST: &str = "session/list";
pub(crate) const SESSION_CANCEL: &str = "session/cancel";
const SESSION_ID_FIELD: &str = "sessionId";
const CWD_FIELD: &str = "cwd";

/// What a frontend's dispatch loop takes, in the order the client sent it.
pub(crate) enum Incoming {
    Request(Request),
    Cancel(Value),
}

/// The methods of one ACP version that the frontend splits.
pub(crate) struct Methods {
    /// Those that open a session, which may run in another folder's worker.
    pub(crate) opens: &'static [&'static str],
    /// Those its dispatch loop answers. The router and the owner answer the
    /// rest.
    pub(crate) served: &'static [&'static str],
}

/// The sessions a dispatch loop serves, by the id the client names them with.
pub(crate) trait Held: Send + 'static {
    fn holds(&self, sid: &str) -> bool;
}

/// A client connection's handler. It runs on the reader, so it decides
/// where each message goes and leaves the work to the dispatch loop, which
/// takes them in arrival order.
pub(crate) struct Front<O: Owner, H: Held> {
    pub(crate) relay: ClientHandler<O>,
    pub(crate) router: Router,
    pub(crate) inbox: UnboundedSender<Incoming>,
    pub(crate) held: H,
    pub(crate) launch_dir: PathBuf,
    pub(crate) relay_enabled: bool,
    pub(crate) methods: &'static Methods,
}

impl<O: Owner, H: Held> Front<O, H> {
    /// A session open here stays here, whatever cwd the request names: a
    /// worker could not take its claim. With no cwd it stays, and parsing
    /// reports the error.
    fn runs_elsewhere(&self, params: &Value) -> bool {
        if !self.relay_enabled {
            return false;
        }
        let named = params.get(SESSION_ID_FIELD).and_then(Value::as_str);
        if named.is_some_and(|sid| self.held.holds(sid)) {
            return false;
        }
        let Some(cwd) = params.get(CWD_FIELD).and_then(Value::as_str) else {
            return false;
        };
        !fs::canonicalize(cwd).is_ok_and(|folder| folder == self.launch_dir)
    }
}

impl<O: Owner, H: Held> Handler for Front<O, H> {
    fn request(&self, request: Request) -> Option<Request> {
        if matches!(request.method.as_str(), INITIALIZE | SESSION_LIST) {
            return self.relay.request(request);
        }
        let request = self.router.route(request)?;
        let method = request.method.as_str();
        if self.methods.opens.contains(&method) && self.runs_elsewhere(&request.params) {
            return self.relay.request(request);
        }
        if !self.methods.served.contains(&method) {
            return Some(request);
        }
        let _ = self.inbox.send(Incoming::Request(request));
        None
    }

    fn notification(&self, notification: Notification) {
        let Some(notification) = self.router.route_notification(notification) else {
            return;
        };
        match notification.method.as_str() {
            SESSION_CANCEL => {
                let _ = self.inbox.send(Incoming::Cancel(notification.params));
            }
            method => debug!(method, "unknown notification"),
        }
    }
}

/// Serves the native wire to a maki peer that asks for it in `initialize`
/// (decision 26), and ACP to everyone else. As with the ACP versions, each
/// `initialize` picks again, until another request fixes the last pick.
pub(crate) struct ByPeer<N, A> {
    /// Dropped before `acp`, so the host it holds is let go before the ACP
    /// dispatch loops see their input end and serving winds down.
    native: N,
    acp: A,
    choice: Mutex<PeerChoice>,
}

#[derive(Default)]
struct PeerChoice {
    native: bool,
    /// Set by the first request other than `initialize`.
    fixed: bool,
}

impl<N: Handler, A: Handler> ByPeer<N, A> {
    pub(crate) fn new(native: N, acp: A) -> Self {
        Self {
            native,
            acp,
            choice: Mutex::default(),
        }
    }

    fn native(&self, request: &Request) -> bool {
        let mut choice = lock(&self.choice);
        match request.method.as_str() {
            INITIALIZE if !choice.fixed => choice.native = native::offered(&request.params),
            INITIALIZE => {}
            _ => choice.fixed = true,
        }
        choice.native
    }
}

impl<N: Handler, A: Handler> Handler for ByPeer<N, A> {
    fn request(&self, request: Request) -> Option<Request> {
        match self.native(&request) {
            true => self.native.request(request),
            false => self.acp.request(request),
        }
    }

    fn notification(&self, notification: Notification) {
        let native = lock(&self.choice).native;
        match native {
            true => self.native.notification(notification),
            false => self.acp.notification(notification),
        }
    }

    fn output_ended(&self) {
        self.native.output_ended();
        self.acp.output_ended();
    }

    fn closed(&self, error: &RpcError) {
        self.native.closed(error);
        self.acp.closed(error);
    }
}

/// What a dispatch loop leaves once the client's input ended: the
/// subscriptions it held and the pumps telling them.
#[derive(Default)]
pub(crate) struct Leftover {
    pub(crate) subscriptions: Vec<SubscriptionId>,
    pub(crate) pumps: Vec<AbortOnDropHandle<()>>,
}

/// Once every frontend let go of `host`: a host nobody else holds shuts
/// down, which ends every session, and each pump drains its session to
/// `SessionEnded`, so every transcript is saved before this returns. A host
/// that lives on, like a daemon's, keeps the sessions running: the
/// connection only detaches from them, and never closes one.
pub(crate) async fn wind_down(host: Weak<dyn SessionApi>, leftovers: Vec<Leftover>) {
    let (subscriptions, pumps): (Vec<_>, Vec<_>) = leftovers
        .into_iter()
        .map(|leftover| (leftover.subscriptions, leftover.pumps))
        .unzip();
    if let Some(host) = host.upgrade() {
        for subscription in subscriptions.iter().flatten() {
            if let Err(e) = host.detach(subscription).await {
                debug!(error = %e, "detached from a session that had already ended");
            }
        }
    }
    join_all(pumps.into_iter().flatten()).await;
}

/// The policy a client's sessions run under for the whole frame (decision
/// 6). Results ride the next prompt, since the client never asked for a
/// turn, so nothing wakes one.
pub(crate) fn policy(background: bool, questions: bool) -> Policy {
    Policy {
        background: if background {
            BackgroundMode::Detached
        } else {
            BackgroundMode::Blocking
        },
        questions: if questions {
            QuestionMode::Ask
        } else {
            QuestionMode::Excluded
        },
        tools: ExcludedTools::default(),
    }
}

/// The same codes and data in ACP v1 and v2. A feature `host` lacks names
/// its version, so the editor shows which maki to upgrade.
pub(crate) fn api_error(error: &ApiError, host: &HostInfo) -> RpcError {
    match error {
        // A session another maki holds is no internal error, nothing broke
        // here, and no `not found`, which would send the client looking for
        // a session it can see in the list. `-32000` is ACP's auth required,
        // so the session it names is the bad param, as the message says.
        ApiError::AlreadyOpen { .. } => RpcError::new(INVALID_PARAMS, error.to_string()),
        // Gone for this client as much as one never made.
        ApiError::NotFound { session } | ApiError::Ended { session } => not_found(&session.0),
        // A value the host refuses, like a model its policy does not allow,
        // a cursor it never announced, a call that is not running or a task
        // that still is.
        ApiError::Rejected {
            code:
                RejectCode::UnknownModel
                | RejectCode::InvalidValue
                | RejectCode::CursorNotCuttable
                | RejectCode::InvalidCursor
                | RejectCode::KeyReused
                | RejectCode::CommandUsage
                | RejectCode::NotRunning
                | RejectCode::StillRunning,
            message,
        } => invalid_params(message),
        _ => rpc_error(AcpError::internal_error().data(Value::String(error.describe(host)))),
    }
}

pub(crate) fn not_found(sid: &str) -> RpcError {
    rpc_error(AcpError::session_not_found(AcpSessionId::from(
        sid.to_owned(),
    )))
}

pub(crate) fn invalid_params(detail: &impl Display) -> RpcError {
    rpc_error(AcpError::invalid_params().data(Value::String(detail.to_string())))
}

pub(crate) fn parse<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|e| invalid_params(&e))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use test_case::test_case;

    use super::*;
    use crate::connection::RESULT;
    use crate::testing::{connect, request};

    const NATIVE_FRONTEND: &str = "native";
    const ACP_FRONTEND: &str = "acp";
    const OTHER: &str = "maki/info";
    const REFUSED: &str = "toolu_01";

    /// Answers every request with its own name.
    struct Named(&'static str);

    impl Handler for Named {
        fn request(&self, request: Request) -> Option<Request> {
            request.respond(Ok(json!(self.0)));
            None
        }
    }

    #[test_case(RejectCode::NotRunning ; "not_running")]
    #[test_case(RejectCode::StillRunning ; "still_running")]
    fn a_call_in_the_wrong_state_is_an_invalid_param(code: RejectCode) {
        let refused = ApiError::Rejected {
            code,
            message: REFUSED.into(),
        };
        let error = api_error(&refused, &HostInfo::default());
        assert_eq!(error.code, INVALID_PARAMS);
        assert_eq!(error.data, Some(json!(REFUSED)));
    }

    #[test_case(&[(INITIALIZE, true)], &[NATIVE_FRONTEND] ; "maki_peer")]
    #[test_case(&[(INITIALIZE, false)], &[ACP_FRONTEND] ; "acp_client")]
    #[test_case(&[(OTHER, true)], &[ACP_FRONTEND] ; "no_initialize_gets_acp")]
    #[test_case(
        &[(INITIALIZE, false), (INITIALIZE, true), (OTHER, false)],
        &[ACP_FRONTEND, NATIVE_FRONTEND, NATIVE_FRONTEND]
        ; "a_repeated_initialize_wins"
    )]
    #[test_case(
        &[(INITIALIZE, true), (OTHER, false), (INITIALIZE, false)],
        &[NATIVE_FRONTEND, NATIVE_FRONTEND, NATIVE_FRONTEND]
        ; "another_request_fixes_the_pick"
    )]
    #[tokio::test]
    async fn a_maki_peer_gets_the_native_wire(sent: &[(&str, bool)], served_by: &[&str]) {
        let (_conn, mut peer) =
            connect(|_| ByPeer::new(Named(NATIVE_FRONTEND), Named(ACP_FRONTEND)));
        let mut answers = Vec::new();
        for (id, (method, maki)) in sent.iter().enumerate() {
            let params = match maki {
                true => native::initialize(),
                false => json!({}),
            };
            peer.send(&request(json!(id), method, params)).await;
            answers.push(peer.recv().await[RESULT].clone());
        }
        assert_eq!(
            answers,
            served_by.iter().map(|name| json!(name)).collect::<Vec<_>>()
        );
    }
}
