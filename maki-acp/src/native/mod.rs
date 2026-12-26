//! maki's own wire between maki processes (decision 26): JSON-RPC on the
//! same [`Connection`](crate::connection::Connection) as ACP, picked at
//! `initialize` by a maki peer. Each `SessionApi` call is one `maki/*`
//! method whose params and result are the `maki-protocol` types, so nothing
//! is mapped and nothing is lost. An enum value one side cannot name
//! crosses as `Unknown` and goes back out unchanged. [`frontend`] serves it
//! on a host, and `RemoteHost` speaks it.

#[cfg(test)]
mod contract;
mod frontend;

pub(crate) use frontend::frontend;
#[cfg(unix)]
pub(crate) use frontend::{Native, acks_late};

use maki_protocol::{
    ApiError, Command, CommandKey, LogEpoch, LoginPage, SessionId, SessionSummary,
    SubscribeRequest, SubscriptionId,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::connection::{METHOD_NOT_FOUND, RpcError};

/// The capability `_meta` key a maki peer selects the wire with, asked in
/// `initialize` and answered by a host that serves it.
const CAPABILITY: &str = "sh.maki/session_api";
/// The one version this build speaks, raised only for a break the
/// append-only rule cannot carry.
const SESSION_API_VERSION: u64 = 1;
const FIRST_SESSION_API_VERSION: u64 = 1;
/// The ACP version a maki peer's `initialize` names, so a host that only
/// speaks ACP still answers it, and says which version it picked.
const ACP_VERSION: u64 = 2;
pub(crate) const PROTOCOL_VERSION: &str = "protocolVersion";
const INFO_FIELD: &str = "info";
/// Where ACP v1 names the agent, which an older maki answers with.
const AGENT_INFO_FIELD: &str = "agentInfo";
const CAPABILITIES_FIELD: &str = "capabilities";
const META_FIELD: &str = "_meta";
const NAME_FIELD: &str = "name";
const VERSION_FIELD: &str = "version";
const AGENT_NAME: &str = "maki";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const NOT_NATIVE: &str =
    "not maki's session API (`sh.maki/session_api`): it is no maki host, or an older one";
const NO_VERSION: &str = "no protocol version";
pub(crate) const UPGRADE: &str = "upgrade this maki to reach it";
const UPGRADE_HOST: &str = "upgrade maki on the host";
const SESSION_API: &str = "session api";

pub(crate) const INFO: &str = "maki/info";
pub(crate) const OPEN: &str = "maki/open";
pub(crate) const LIST: &str = "maki/list";
pub(crate) const SEND: &str = "maki/send";
pub(crate) const SUBSCRIBE: &str = "maki/subscribe";
pub(crate) const DETACH: &str = "maki/detach";
pub(crate) const CLOSE: &str = "maki/close";
pub(crate) const DELETE: &str = "maki/delete";
pub(crate) const LOGIN: &str = "maki/login";
pub(crate) const LOGIN_DONE: &str = "maki/login/done";
pub(crate) const LOGOUT: &str = "maki/logout";
/// Notifications of the client.
pub(crate) const LOGIN_PASTE: &str = "maki/login/paste";
pub(crate) const DROP: &str = "maki/drop";
/// Notifications of the host.
pub(crate) const EVENT: &str = "maki/event";
pub(crate) const END: &str = "maki/end";
/// Every refusal of the host. `data` is the `ApiError` itself.
pub(crate) const API_ERROR: i32 = -32001;

/// The client's number for one stream on its connection, picked before it
/// subscribes. So it can read the events that beat the answer, and a
/// rebind of the same subscription never mixes in the old stream's last
/// events.
pub(crate) type StreamTag = u64;

#[derive(Serialize, Deserialize)]
pub(crate) struct SendParams {
    pub(crate) subscription: SubscriptionId,
    pub(crate) key: CommandKey,
    pub(crate) command: Command,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Subscribe {
    pub(crate) stream: StreamTag,
    pub(crate) request: SubscribeRequest,
}

/// `Subscription` without its events, which follow as [`EVENT`]s.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Subscribed {
    pub(crate) id: SubscriptionId,
    pub(crate) epoch: LogEpoch,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Detach {
    pub(crate) subscription: SubscriptionId,
}

/// `close` and `delete`.
#[derive(Serialize, Deserialize)]
pub(crate) struct Session {
    pub(crate) session: SessionId,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Logout {
    pub(crate) provider: String,
}

/// The answer of a call that only ends, like `detach`. An object, so a
/// later version can add to it and an older client still reads it.
#[derive(Serialize, Deserialize)]
pub(crate) struct Done {}

/// An object, so it can grow, like a page cursor, without breaking a client.
#[derive(Serialize, Deserialize)]
pub(crate) struct Listed {
    pub(crate) sessions: Vec<SessionSummary>,
}

/// `LoginFlow` without its handles: `login` names it in [`LOGIN_PASTE`] and
/// [`LOGIN_DONE`].
#[derive(Serialize, Deserialize)]
pub(crate) struct Login {
    pub(crate) login: u64,
    pub(crate) page: Option<LoginPage>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct LoginId {
    pub(crate) login: u64,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Paste {
    pub(crate) login: u64,
    pub(crate) text: String,
}

/// A `Sequenced` of one stream. The client reads `sequenced` as a `Value`
/// first, so an event it cannot read still names its stream.
#[derive(Serialize, Deserialize)]
pub(crate) struct Event<T> {
    pub(crate) stream: StreamTag,
    pub(crate) sequenced: T,
}

/// [`END`], when the host ended a stream, and [`DROP`], when the client let
/// one go.
#[derive(Serialize, Deserialize)]
pub(crate) struct Tagged {
    pub(crate) stream: StreamTag,
}

/// The session api version an `initialize` or its answer names.
fn session_api(initialize: &Value) -> Option<u64> {
    initialize
        .get(CAPABILITIES_FIELD)
        .and_then(|capabilities| capabilities.get(META_FIELD))
        .and_then(|meta| meta.get(CAPABILITY))
        .and_then(Value::as_u64)
}

/// Whether a maki peer asks for the wire in its `initialize`, at any
/// version: the host answers the one both speak.
pub(crate) fn offered(initialize: &Value) -> bool {
    session_api(initialize).is_some_and(|version| version >= FIRST_SESSION_API_VERSION)
}

/// What a maki peer's `initialize` asks. Shaped as v2's, so an older maki
/// serves it as ACP and answers with the version it picked.
pub(crate) fn initialize() -> Value {
    initialize_at(SESSION_API_VERSION)
}

/// A native host's answer: the lower of the version asked and its own, so a
/// newer host never speaks past what an older client knows.
pub(crate) fn initialized(asked: &Value) -> Value {
    let version =
        session_api(asked).map_or(SESSION_API_VERSION, |asked| asked.min(SESSION_API_VERSION));
    initialize_at(version)
}

fn initialize_at(session_api: u64) -> Value {
    json!({
        PROTOCOL_VERSION: ACP_VERSION,
        INFO_FIELD: { NAME_FIELD: AGENT_NAME, VERSION_FIELD: VERSION },
        CAPABILITIES_FIELD: { META_FIELD: { CAPABILITY: session_api } },
    })
}

/// Takes only the version this build speaks. A host that serves ACP
/// instead, or another session api version, is refused under what it
/// offered, naming the maki version of both sides, so a person knows
/// which one to upgrade.
pub(crate) fn check_initialized(answer: &Value, peer: &str) -> Result<(), ApiError> {
    let theirs = answer
        .get(INFO_FIELD)
        .or_else(|| answer.get(AGENT_INFO_FIELD))
        .and_then(|info| info.get(VERSION_FIELD))
        .and_then(Value::as_str)
        .map_or_else(String::new, |version| format!(" (maki {version})"));
    let message = match session_api(answer) {
        Some(SESSION_API_VERSION) => return Ok(()),
        Some(version) => {
            let upgrade = match version > SESSION_API_VERSION {
                true => UPGRADE,
                false => UPGRADE_HOST,
            };
            format!(
                "{peer} speaks {SESSION_API} v{version}{theirs}, this maki {VERSION} speaks v{SESSION_API_VERSION}, {upgrade}"
            )
        }
        None => {
            let offered = answer
                .get(PROTOCOL_VERSION)
                .and_then(Value::as_u64)
                .map_or_else(
                    || NO_VERSION.to_owned(),
                    |version| format!("ACP v{version}"),
                );
            format!("{peer} offered {offered}{theirs} to this maki {VERSION}, {NOT_NATIVE}")
        }
    };
    Err(ApiError::Incompatible { message })
}

/// The `ApiError` whole in `data`, so the client gets the very one back.
pub(crate) fn rpc_error(error: &ApiError) -> RpcError {
    RpcError {
        code: API_ERROR,
        message: error.to_string(),
        data: serde_json::to_value(error).ok(),
    }
}

/// A host without `method` is an older one, which no resend changes, so it
/// is `Unsupported` under the method's name. Anything else but a host's
/// refusal failed on the way, like a lost connection.
pub(crate) fn api_error(method: &str, error: RpcError) -> ApiError {
    let RpcError {
        code,
        message,
        data,
    } = error;
    if code == METHOD_NOT_FOUND {
        return ApiError::Unsupported {
            feature: method.to_owned(),
        };
    }
    data.filter(|_| code == API_ERROR)
        .and_then(|data| serde_json::from_value(data).ok())
        .unwrap_or(ApiError::Transport { message })
}

#[cfg(test)]
mod tests {
    use maki_protocol::RejectCode;
    use test_case::test_case;

    use super::*;
    use crate::connection::INTERNAL_ERROR;

    const MESSAGE: &str = "refused";
    const FEATURE: &str = "a_feature_from_the_future";
    const FUTURE_CODE: &str = "a_code_from_the_future";
    const PEER: &str = "the host";
    const TYPE_FIELD: &str = "type";
    const DETAIL_FIELD: &str = "detail";
    const V1_OFFERED: &str = "offered ACP v1";
    const V2_OFFERED: &str = "offered ACP v2";
    const NEWER_SESSION_API: &str = "the host speaks session api";
    const HOST_VERSION: &str = "9.9.9";

    #[test_case(ApiError::Rejected { code: RejectCode::KeyReused, message: MESSAGE.into() } ; "rejected")]
    #[test_case(ApiError::Rejected { code: RejectCode::Unknown(json!(FUTURE_CODE)), message: MESSAGE.into() } ; "unknown_reject_code")]
    #[test_case(ApiError::Unsupported { feature: FEATURE.into() } ; "unsupported")]
    #[test_case(ApiError::NotSubscribed { subscription: SubscriptionId(MESSAGE.into()) } ; "not_subscribed")]
    #[test_case(ApiError::Unknown(json!({ TYPE_FIELD: FUTURE_CODE, DETAIL_FIELD: MESSAGE })) ; "unknown_error")]
    fn a_refusal_crosses_whole(error: ApiError) {
        assert_eq!(api_error(LIST, rpc_error(&error)), error);
    }

    #[test]
    fn a_failure_on_the_way_is_transport() {
        let lost = RpcError::internal(MESSAGE);
        assert_eq!(
            api_error(LIST, lost),
            ApiError::Transport {
                message: MESSAGE.into()
            }
        );
        let refusal = ApiError::Rejected {
            code: RejectCode::KeyReused,
            message: MESSAGE.into(),
        };
        let foreign = RpcError {
            code: INTERNAL_ERROR,
            message: MESSAGE.into(),
            data: serde_json::to_value(refusal).ok(),
        };
        assert!(matches!(
            api_error(LIST, foreign),
            ApiError::Transport { .. }
        ));
    }

    /// A resend never reaches a method the host lacks, so it is no
    /// `Transport` failure a caller would retry.
    #[test]
    fn a_method_the_host_lacks_is_unsupported() {
        let missing = RpcError::new(METHOD_NOT_FOUND, MESSAGE);
        assert_eq!(
            api_error(LIST, missing),
            ApiError::Unsupported {
                feature: LIST.into()
            }
        );
    }

    #[test_case(json!({ PROTOCOL_VERSION: 1 }), V1_OFFERED ; "v1")]
    #[test_case(json!({ PROTOCOL_VERSION: 2, CAPABILITIES_FIELD: {} }), V2_OFFERED ; "v2")]
    #[test_case(json!({}), NO_VERSION ; "nothing")]
    #[test_case(initialize_at(SESSION_API_VERSION + 1), NEWER_SESSION_API ; "newer_session_api")]
    fn a_host_without_the_wire_is_named(answer: Value, named: &str) {
        let Err(ApiError::Incompatible { message }) = check_initialized(&answer, PEER) else {
            panic!("{answer} was taken for the native wire");
        };
        assert!(message.contains(named), "{message}");
    }

    /// Which maki to upgrade is the first thing a person needs.
    #[test_case(json!({ PROTOCOL_VERSION: 1, AGENT_INFO_FIELD: { VERSION_FIELD: HOST_VERSION } }) ; "an_older_maki_on_acp")]
    #[test_case(json!({
        PROTOCOL_VERSION: ACP_VERSION,
        INFO_FIELD: { NAME_FIELD: AGENT_NAME, VERSION_FIELD: HOST_VERSION },
        CAPABILITIES_FIELD: { META_FIELD: { CAPABILITY: SESSION_API_VERSION + 1 } },
    }) ; "a_newer_session_api")]
    fn a_refused_host_names_both_versions(answer: Value) {
        let Err(ApiError::Incompatible { message }) = check_initialized(&answer, PEER) else {
            panic!("{answer} was taken for the native wire");
        };
        for named in [HOST_VERSION, VERSION] {
            assert!(message.contains(named), "{message}");
        }
    }

    #[test_case(SESSION_API_VERSION ; "the_same")]
    #[test_case(SESSION_API_VERSION + 1 ; "a_newer_client")]
    fn a_native_host_answers_the_version_both_speak(asked: u64) {
        let asked = initialize_at(asked);
        assert!(offered(&asked));
        assert!(check_initialized(&initialized(&asked), PEER).is_ok());
    }
}
