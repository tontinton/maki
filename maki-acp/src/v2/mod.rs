//! ACP v2, which every client speaks in the end (decision 1): the frontend a
//! connection gets when its `initialize` asks for v2, and the [`codec`]
//! between `SessionEvent` and v2 `session/update`.

pub mod codec;
mod negotiate;

pub(crate) use negotiate::Negotiated;

use std::sync::Mutex;

use agent_client_protocol_schema::ProtocolVersion;
use agent_client_protocol_schema::v2::{
    AGENT_METHOD_NAMES, AgentCapabilities, Implementation, InitializeResponse,
};
use serde_json::Value;

use crate::connection::{Handler, INVALID_PARAMS, Request, RpcError, lock};
use crate::pump::encode;
use crate::v2::codec::Peer;

/// Whether a client asking for v2 gets it. Off until the v2 session methods
/// land, since a v2 client could do nothing past `initialize`.
pub(crate) const V2_ENABLED: bool = false;
const AGENT_NAME: &str = "maki";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const INITIALIZE: &str = AGENT_METHOD_NAMES.initialize;
const PROTOCOL_VERSION: &str = "protocolVersion";
const CAPABILITIES_META: &str = "/capabilities/_meta";

/// Serves a v2 connection. So far it answers `initialize` and learns what
/// the client reads. Every other method is not found until WP9's session
/// methods land.
#[derive(Default)]
pub(crate) struct Front {
    /// How the session pumps encode for this client.
    peer: Mutex<Peer>,
}

impl Front {
    /// Only `protocolVersion` must parse. The rest of the request is read
    /// as far as it can be, as v2 asks of a receiver, so a client with an
    /// odd capability still gets in.
    fn initialize(&self, params: &Value) -> Result<Value, RpcError> {
        let version = params
            .get(PROTOCOL_VERSION)
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, format!("no `{PROTOCOL_VERSION}`")))?;
        serde_json::from_value::<ProtocolVersion>(version.clone())
            .map_err(|e| RpcError::new(INVALID_PARAMS, e.to_string()))?;
        let meta = params.pointer(CAPABILITIES_META).and_then(Value::as_object);
        *lock(&self.peer) = Peer::from_capabilities(meta);
        encode(initialize_response())
    }
}

impl Handler for Front {
    fn request(&self, request: Request) -> Option<Request> {
        if request.method != INITIALIZE {
            return Some(request);
        }
        let Request {
            params, responder, ..
        } = request;
        responder.respond(self.initialize(&params));
        None
    }
}

fn initialize_response() -> InitializeResponse {
    InitializeResponse::new(
        ProtocolVersion::V2,
        Implementation::new(AGENT_NAME, VERSION),
    )
    .capabilities(AgentCapabilities::new().meta(codec::advertised()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use test_case::test_case;

    use super::*;
    use crate::v2::codec::{EVENTS_CAPABILITY, EVENTS_VERSION};

    const RESULT_VERSION: &str = "/protocolVersion";
    const ODD: &str = "odd";
    const V2: u16 = 2;
    const INFO_FIELD: &str = "info";
    const CAPABILITIES_FIELD: &str = "capabilities";
    const AUTH_FIELD: &str = "auth";
    const META_FIELD: &str = "_meta";

    #[test_case(json!({ PROTOCOL_VERSION: V2 }), Peer::Plain ; "version_alone")]
    #[test_case(
        json!({ PROTOCOL_VERSION: V2, INFO_FIELD: ODD, CAPABILITIES_FIELD: { AUTH_FIELD: ODD, META_FIELD: { EVENTS_CAPABILITY: EVENTS_VERSION } } }),
        Peer::Maki
        ; "unreadable_fields_beside_the_meta"
    )]
    #[test_case(json!({ PROTOCOL_VERSION: V2, CAPABILITIES_FIELD: ODD }), Peer::Plain ; "unreadable_capabilities")]
    #[test_case(json!({ PROTOCOL_VERSION: V2, CAPABILITIES_FIELD: { META_FIELD: ODD } }), Peer::Plain ; "unreadable_meta")]
    fn initialize_reads_what_it_can(params: Value, peer: Peer) {
        let front = Front::default();
        let answer = front.initialize(&params).unwrap();
        assert_eq!(answer.pointer(RESULT_VERSION), Some(&json!(V2)));
        assert_eq!(*lock(&front.peer), peer);
    }

    #[test_case(json!({}) ; "no_version")]
    #[test_case(json!({ PROTOCOL_VERSION: ODD }) ; "unreadable_version")]
    fn initialize_needs_a_version(params: Value) {
        let error = Front::default().initialize(&params).unwrap_err();
        assert_eq!(error.code, INVALID_PARAMS);
    }
}
