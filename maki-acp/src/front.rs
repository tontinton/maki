//! What the frontends of every ACP version share: how a client connection's
//! messages split between the relay and the version's dispatch loop, how
//! the host's refusals read on the wire, and how serving winds down.

use std::fmt::Display;
use std::fs;
use std::path::PathBuf;
use std::sync::Weak;

use agent_client_protocol_schema::v1::{Error as AcpError, SessionId as AcpSessionId};
use futures::future::join_all;
use maki_protocol::{
    ApiError, BackgroundMode, ExcludedTools, Policy, QuestionMode, RejectCode, SessionApi,
    SubscriptionId,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::task::AbortOnDropHandle;
use tracing::debug;

use crate::connection::{Handler, INVALID_PARAMS, Notification, Request, RpcError};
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

/// The same codes and data in ACP v1 and v2.
pub(crate) fn api_error(error: &ApiError) -> RpcError {
    match error {
        // A session another maki holds is no internal error, nothing broke
        // here, and no `not found`, which would send the client looking for
        // a session it can see in the list. `-32000` is ACP's auth required,
        // so the session it names is the bad param, as the message says.
        ApiError::AlreadyOpen { .. } => RpcError::new(INVALID_PARAMS, error.to_string()),
        // Gone for this client as much as one never made.
        ApiError::NotFound { session } | ApiError::Ended { session } => not_found(&session.0),
        // A value the host refuses, like a model its policy does not allow,
        // a cursor it never announced or a call that is not running.
        ApiError::Rejected {
            code:
                RejectCode::UnknownModel
                | RejectCode::InvalidValue
                | RejectCode::CursorNotCuttable
                | RejectCode::InvalidCursor
                | RejectCode::KeyReused
                | RejectCode::CommandUsage
                | RejectCode::NotRunning,
            message,
        } => invalid_params(message),
        _ => rpc_error(AcpError::internal_error().data(Value::String(error.to_string()))),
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
