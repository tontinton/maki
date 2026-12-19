//! ACP v2, which every client speaks in the end (decision 1): the frontend a
//! connection gets when its `initialize` asks for v2, and the [`codec`]
//! between `SessionEvent` and v2 `session/update`.

pub mod codec;
mod extensions;
mod login;
mod negotiate;
mod pump;
mod server;
mod translate;

pub(crate) use negotiate::Negotiated;
pub(crate) use server::Frontend;

use std::sync::{Arc, Mutex, Weak};

use agent_client_protocol_schema::ProtocolVersion;
use agent_client_protocol_schema::v2::{
    AGENT_METHOD_NAMES, AgentCapabilities, ClientCapabilities, Implementation, InitializeResponse,
    ListSessionsRequest, McpCapabilities, McpHttpCapabilities, McpStdioCapabilities,
    PromptCapabilities, PromptEmbeddedContextCapabilities, PromptImageCapabilities,
    SessionCapabilities, SessionDeleteCapabilities, SessionForkCapabilities,
};
use futures::future::BoxFuture;
use maki_protocol::{HostInfo, ListFilter, SessionApi, Subscriber};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::connection::{INVALID_PARAMS, RpcError, lock};
use crate::front::{api_error, invalid_params, parse};
use crate::pump::encode;
use crate::router::Owner;
use crate::server::SHUTTING_DOWN;
use crate::v2::codec::Peer;
use crate::v2::extensions::Served;

const AGENT_NAME: &str = "maki";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const INITIALIZE: &str = AGENT_METHOD_NAMES.initialize;
const PROTOCOL_VERSION: &str = "protocolVersion";
const CAPABILITIES: &str = "/capabilities";
const CAPABILITIES_META: &str = "/capabilities/_meta";
const INFO: &str = "/info";
const NO_PAGES: &str = "every session is listed at once, so no cursor was ever issued";

/// What the client's `initialize` said it reads and answers.
#[derive(Clone)]
pub(crate) struct Client {
    /// How the codec encodes for it.
    pub(crate) peer: Peer,
    pub(crate) subscriber: Subscriber,
    /// The `_sh.maki/*` methods it is served.
    pub(crate) extensions: Served,
}

impl Default for Client {
    fn default() -> Self {
        Self {
            peer: Peer::default(),
            subscriber: translate::subscriber(None, None),
            extensions: Served::default(),
        }
    }
}

impl Client {
    /// Only `protocolVersion` must parse. The rest of the request is read
    /// as far as it can be, as v2 asks of a receiver, so a client with an
    /// odd capability still gets in.
    fn initialize(params: &Value, host: &HostInfo) -> Result<Self, RpcError> {
        let version = params
            .get(PROTOCOL_VERSION)
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, format!("no `{PROTOCOL_VERSION}`")))?;
        serde_json::from_value::<ProtocolVersion>(version.clone())
            .map_err(|e| RpcError::new(INVALID_PARAMS, e.to_string()))?;
        let meta = params.pointer(CAPABILITIES_META).and_then(Value::as_object);
        let capabilities = readable::<ClientCapabilities>(params, CAPABILITIES);
        let info = readable::<Implementation>(params, INFO);
        let peer = Peer::from_capabilities(meta);
        Ok(Self {
            peer,
            subscriber: translate::subscriber(capabilities.as_ref(), info.as_ref()),
            extensions: Served::negotiate(peer, meta, host),
        })
    }

    /// It opens sign-in pages, so it can be offered logins.
    pub(crate) fn opens_pages(&self) -> bool {
        self.subscriber.asks.auth
    }
}

fn readable<T: DeserializeOwned>(params: &Value, pointer: &str) -> Option<T> {
    serde_json::from_value(params.pointer(pointer)?.clone()).ok()
}

/// What the router asks of this process for a v2 client: the `initialize`
/// answer and the sessions the host knows.
pub(crate) struct Local {
    /// Weak, so the client connection never keeps the host up at shutdown.
    host: Weak<dyn SessionApi>,
    client: Arc<Mutex<Client>>,
}

impl Owner for Local {
    fn initialize(&self, params: &Value) -> Result<Value, RpcError> {
        let host = self
            .host
            .upgrade()
            .map(|host| host.info())
            .unwrap_or_default();
        let client = Client::initialize(params, &host)?;
        let answer = encode(initialize_response(&host, &client));
        *lock(&self.client) = client;
        answer
    }

    fn stored_sessions(&self, params: &Value) -> BoxFuture<'static, Result<Vec<Value>, RpcError>> {
        let request = parse::<ListSessionsRequest>(params.clone());
        let host = self.host.upgrade();
        Box::pin(async move {
            let request = request?;
            if request.cursor.is_some() {
                return Err(invalid_params(&NO_PAGES));
            }
            let host = host.ok_or_else(|| RpcError::internal(SHUTTING_DOWN))?;
            let filter = ListFilter {
                cwd: request.cwd.map(|cwd| cwd.0),
                live_only: false,
            };
            let summaries = host
                .list(filter)
                .await
                .map_err(|e| api_error(&e, &host.info()))?;
            summaries
                .into_iter()
                .map(translate::listed)
                .map(encode)
                .collect()
        })
    }
}

/// The baseline session methods, `session/delete` and `session/fork`, the
/// host's logins for a client that opens their pages, and in `_meta` what
/// [`extensions::advertised`] says.
fn initialize_response(host: &HostInfo, client: &Client) -> InitializeResponse {
    let session = SessionCapabilities::new()
        .prompt(
            PromptCapabilities::new()
                .image(PromptImageCapabilities::new())
                .embedded_context(PromptEmbeddedContextCapabilities::new()),
        )
        .mcp(
            McpCapabilities::new()
                .stdio(McpStdioCapabilities::new())
                .http(McpHttpCapabilities::new()),
        )
        .delete(SessionDeleteCapabilities::new())
        .fork(SessionForkCapabilities::new());
    InitializeResponse::new(
        ProtocolVersion::V2,
        Implementation::new(AGENT_NAME, VERSION),
    )
    .capabilities(
        AgentCapabilities::new()
            .session(session)
            .meta(extensions::advertised(host)),
    )
    .auth_methods(login::auth_methods(host, client.opens_pages()))
}

#[cfg(test)]
mod tests {
    use maki_server::LocalHost;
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
    const CLIENT_NAME: &str = "zed";
    const CLIENT_VERSION: &str = "1.0.0";
    const LIST_CURSOR: &str = "cursor";

    fn local() -> Local {
        Local {
            host: Weak::<LocalHost>::new(),
            client: Arc::default(),
        }
    }

    #[test_case(json!({ PROTOCOL_VERSION: V2 }), Peer::Plain ; "version_alone")]
    #[test_case(
        json!({ PROTOCOL_VERSION: V2, INFO_FIELD: ODD, CAPABILITIES_FIELD: { AUTH_FIELD: ODD, META_FIELD: { EVENTS_CAPABILITY: EVENTS_VERSION } } }),
        Peer::Maki
        ; "unreadable_fields_beside_the_meta"
    )]
    #[test_case(json!({ PROTOCOL_VERSION: V2, CAPABILITIES_FIELD: ODD }), Peer::Plain ; "unreadable_capabilities")]
    #[test_case(json!({ PROTOCOL_VERSION: V2, CAPABILITIES_FIELD: { META_FIELD: ODD } }), Peer::Plain ; "unreadable_meta")]
    fn initialize_reads_what_it_can(params: Value, peer: Peer) {
        let local = local();
        let answer = local.initialize(&params).unwrap();
        assert_eq!(answer.pointer(RESULT_VERSION), Some(&json!(V2)));
        assert_eq!(lock(&local.client).peer, peer);
    }

    #[test_case(json!({}) ; "no_version")]
    #[test_case(json!({ PROTOCOL_VERSION: ODD }) ; "unreadable_version")]
    fn initialize_needs_a_version(params: Value) {
        let error = local().initialize(&params).unwrap_err();
        assert_eq!(error.code, INVALID_PARAMS);
    }

    #[tokio::test]
    async fn a_list_takes_no_cursor_it_never_issued() {
        let error = local()
            .stored_sessions(&json!({ LIST_CURSOR: ODD }))
            .await
            .unwrap_err();
        assert_eq!(error.code, INVALID_PARAMS);
    }

    #[test_case(json!({}), false, false ; "no_elicitation")]
    #[test_case(json!({"elicitation": {"form": {}}}), true, false ; "forms")]
    #[test_case(json!({"elicitation": {"form": {}, "url": {}}}), true, true ; "forms_and_pages")]
    fn a_client_is_asked_what_it_renders(capabilities: Value, question: bool, auth: bool) {
        let params = json!({
            PROTOCOL_VERSION: V2,
            CAPABILITIES_FIELD: capabilities,
            INFO_FIELD: {"name": CLIENT_NAME, "version": CLIENT_VERSION},
        });

        let client = Client::initialize(&params, &HostInfo::default()).unwrap();

        let asks = &client.subscriber.asks;
        assert!(asks.permission);
        assert_eq!((asks.question, asks.auth), (question, auth));
        assert_eq!(client.subscriber.client.name, CLIENT_NAME);
    }
}
