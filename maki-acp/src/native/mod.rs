//! maki's own wire between maki processes (decision 26): JSON-RPC on the
//! same [`Connection`](crate::connection::Connection) as ACP, on the sockets of
//! the hosts alone. Each `SessionApi` call is one `maki/*`
//! method whose params and result are the `maki-protocol` types, so nothing
//! is mapped and nothing is lost. Both sides speak the same [`WIRE`], or the
//! client says what to do. [`serve()`] serves it on a host, and `RemoteHost`
//! speaks it.

#[cfg(test)]
mod contract;
mod frontend;
mod serve;
pub(crate) mod terminal;

pub(crate) use frontend::Seats;
pub(crate) use serve::serve;

use maki_protocol::{
    ApiError, Command, CommandKey, LogEpoch, SessionId, SessionSummary, SubscribeRequest,
    SubscriptionId, plain_line,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::connection::{INVALID_PARAMS, METHOD_NOT_FOUND, RpcError};

/// The capability `_meta` key a maki peer selects the wire with, asked in
/// `initialize` and answered by a host that serves it. Each side names its
/// own [`WIRE`] there. A build from before the hash names 1.
const CAPABILITY: &str = "sh.maki/session_api";
/// What this build speaks: the hash of all that crosses between two makis, so
/// nobody can forget to raise it. Two builds of one wire understand each other,
/// and no others try. `the_wire_is_the_hash_of_its_schema` says what to set.
pub(crate) const WIRE: u64 = 0x3a10_c636_cb01_274c;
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
const NOT_NATIVE: &str = "not maki's session API (`sh.maki/session_api`): that is a plain `maki acp`, which only serves editors, an older maki, or no maki";
const NO_VERSION: &str = "no protocol version";
const NOT_READ: &str = "the host could not read";
pub(crate) const ANOTHER_WIRE: &str = "speaks another wire than this maki";

pub(crate) const INFO: &str = "maki/info";
pub(crate) const OPEN: &str = "maki/open";
pub(crate) const LIST: &str = "maki/list";
pub(crate) const SEND: &str = "maki/send";
pub(crate) const SUBSCRIBE: &str = "maki/subscribe";
pub(crate) const DETACH: &str = "maki/detach";
pub(crate) const CLOSE: &str = "maki/close";
pub(crate) const DELETE: &str = "maki/delete";
pub(crate) const FILES: &str = "maki/files";
pub(crate) const TRUST: &str = "maki/trust";
pub(crate) const TERMINAL: &str = "maki/terminal";
pub(crate) const TERMINAL_INPUT: &str = "maki/terminal/input";
/// The notification of the client.
pub(crate) const DROP: &str = "maki/drop";
/// Notifications of the host.
pub(crate) const EVENT: &str = "maki/event";
pub(crate) const END: &str = "maki/end";
/// The request of the host.
pub(crate) const TERMINAL_OUTPUT: &str = "maki/terminal/output";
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
    pub(crate) resumed: bool,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Detach {
    pub(crate) subscription: SubscriptionId,
}

/// `close`, `delete` and `trust`.
#[derive(Serialize, Deserialize)]
pub(crate) struct Session {
    pub(crate) session: SessionId,
}

/// The answer of a call that only ends, like `detach`.
#[derive(Serialize, Deserialize)]
pub(crate) struct Done {}

/// The answer of `list`.
#[derive(Serialize, Deserialize)]
pub(crate) struct Listed {
    pub(crate) sessions: Vec<SessionSummary>,
}

/// A `Sequenced` of one stream.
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

/// The wire an `initialize` or its answer names.
fn wire(initialize: &Value) -> Option<u64> {
    initialize
        .get(CAPABILITIES_FIELD)
        .and_then(|capabilities| capabilities.get(META_FIELD))
        .and_then(|meta| meta.get(CAPABILITY))
        .and_then(Value::as_u64)
}

/// Whether a maki peer sent this `initialize`, of any wire. The host answers it
/// with its own, so one of another wire knows whom it reached and leaves.
pub(crate) fn offered(initialize: &Value) -> bool {
    wire(initialize).is_some()
}

/// What a maki client's `initialize` asks, and what a host answers. Shaped as
/// ACP v2's, so an older maki serves it as ACP and answers with the version it
/// picked. No build may change the shape, or the others cannot say why they
/// refuse it.
pub(crate) fn initialize() -> Value {
    initialize_at(WIRE)
}

fn initialize_at(wire: u64) -> Value {
    json!({
        PROTOCOL_VERSION: ACP_VERSION,
        INFO_FIELD: { NAME_FIELD: AGENT_NAME, VERSION_FIELD: VERSION },
        CAPABILITIES_FIELD: { META_FIELD: { CAPABILITY: wire } },
    })
}

/// Takes only the wire this build speaks. A host that serves ACP instead, or
/// another wire, is refused naming the maki version of both sides. `ways_out`
/// tells a person what to do about another wire.
pub(crate) fn check_initialized(
    answer: &Value,
    peer: &str,
    ways_out: &str,
) -> Result<(), ApiError> {
    let theirs = answer
        .get(INFO_FIELD)
        .or_else(|| answer.get(AGENT_INFO_FIELD))
        .and_then(|info| info.get(VERSION_FIELD))
        .and_then(Value::as_str)
        .map_or_else(String::new, |version| {
            format!(" (maki {})", plain_line(version))
        });
    let message = match wire(answer) {
        Some(WIRE) => return Ok(()),
        Some(_) => format!("{peer}{theirs} {ANOTHER_WIRE} {VERSION}. {ways_out}"),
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

/// A peer without `method` is none a resend changes, so it is `Unsupported`
/// under the method's name. Nor does one change what one side cannot read of
/// the other. Anything else but a host's refusal failed on the way, like a lost
/// connection.
pub(crate) fn api_error(method: &str, error: RpcError) -> ApiError {
    let RpcError {
        code,
        message,
        data,
    } = error;
    match code {
        METHOD_NOT_FOUND => ApiError::Unsupported {
            feature: method.to_owned(),
        },
        API_ERROR => data
            .and_then(|data| serde_json::from_value(data).ok())
            .unwrap_or(ApiError::Incompatible { message }),
        INVALID_PARAMS => {
            let why = data.as_ref().and_then(Value::as_str).unwrap_or(&message);
            ApiError::Incompatible {
                message: format!("{NOT_READ} {method}: {why}"),
            }
        }
        _ => ApiError::Transport { message },
    }
}

#[cfg(test)]
mod tests {
    use maki_protocol::{
        AskKinds, Bytes, ClientInfo, ClientKind, OpenTerminal, RejectCode, Subscriber,
        TerminalProgram, TerminalSize,
    };
    use maki_providers::LOG_FORMAT_VERSION;
    use maki_storage::paths::fnv1a_64;
    use serde_json::to_string;
    use test_case::test_case;

    use super::terminal::{Exited, Opening, Piece};
    use super::*;
    use crate::connection::INTERNAL_ERROR;

    const MESSAGE: &str = "refused";
    const FEATURE: &str = "a_feature_from_the_future";
    const FUTURE_CODE: &str = "a_code_from_the_future";
    const PEER: &str = "the host";
    const TYPE_FIELD: &str = "type";
    const V1_OFFERED: &str = "offered ACP v1";
    const V2_OFFERED: &str = "offered ACP v2";
    const HOST_VERSION: &str = "9.9.9";
    const WAYS_OUT: &str = "wait for the end of the run";
    const BEFORE_THE_HASH: u64 = 1;
    const SCHEMA: &str =
        include_str!("../../../maki-protocol/src/snapshots/maki_protocol__tests__schema.snap");
    const END_OF_HEADER: &str = "---";
    /// Change the word when something on the wire takes another meaning and keeps its shape.
    const MEANING: &str = "lines of any length";
    const TAKEN_FOR_NATIVE: &str = "a host of another wire was taken for one of this";
    const LEFT_WITHOUT_A_WORD: &str = "a maki client was taken for an editor";

    #[test_case(ApiError::Rejected { code: RejectCode::KeyReused, message: MESSAGE.into() } ; "rejected")]
    #[test_case(ApiError::Unsupported { feature: FEATURE.into() } ; "unsupported")]
    #[test_case(ApiError::NotSubscribed { subscription: SubscriptionId(MESSAGE.into()) } ; "not_subscribed")]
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

    /// As `Transport` it would be sent again, and get the same answer for ever.
    #[test_case(API_ERROR, json!({ TYPE_FIELD: FUTURE_CODE }), MESSAGE ; "a_refusal_the_client_cannot_read")]
    #[test_case(INVALID_PARAMS, json!(FUTURE_CODE), FUTURE_CODE ; "a_call_the_host_cannot_read")]
    fn what_one_side_cannot_read_is_final(code: i32, data: Value, why: &str) {
        let refusal = RpcError {
            code,
            message: MESSAGE.into(),
            data: Some(data),
        };
        let told = api_error(LIST, refusal);
        assert!(
            matches!(&told, ApiError::Incompatible { message } if message.contains(why)),
            "{told:?}"
        );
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
    #[test_case(initialize_at(BEFORE_THE_HASH), ANOTHER_WIRE ; "another_wire")]
    fn a_host_without_the_wire_is_named(answer: Value, named: &str) {
        let message = refusal(&answer);
        assert!(message.contains(named), "{message}");
    }

    fn refusal(answer: &Value) -> String {
        match check_initialized(answer, PEER, WAYS_OUT) {
            Err(ApiError::Incompatible { message }) => message,
            _ => panic!("{TAKEN_FOR_NATIVE}: {answer}"),
        }
    }

    /// Whom he reached is the first thing a person needs, and then what to do.
    #[test_case(json!({ PROTOCOL_VERSION: 1, AGENT_INFO_FIELD: { VERSION_FIELD: HOST_VERSION } }), "" ; "an_older_maki_on_acp")]
    #[test_case(json!({
        PROTOCOL_VERSION: ACP_VERSION,
        INFO_FIELD: { NAME_FIELD: AGENT_NAME, VERSION_FIELD: HOST_VERSION },
        CAPABILITIES_FIELD: { META_FIELD: { CAPABILITY: BEFORE_THE_HASH } },
    }), WAYS_OUT ; "another_wire")]
    fn a_refused_host_names_both_versions(answer: Value, ways_out: &str) {
        let message = refusal(&answer);
        for named in [HOST_VERSION, VERSION, ways_out] {
            assert!(message.contains(named), "{message}");
        }
    }

    /// It stands on the plain terminal, ahead of the commands of this side.
    #[test]
    fn a_refused_host_adds_no_line_by_its_version() {
        let mut answer = initialize_at(BEFORE_THE_HASH);
        answer[INFO_FIELD] = json!({ VERSION_FIELD: format!("{HOST_VERSION}\n  reboot\n") });
        let message = refusal(&answer);
        assert!(message.contains(HOST_VERSION), "{message}");
        assert!(!message.contains('\n'), "{message}");
    }

    /// Each side only reads what the other says, and no build has to know which of the two
    /// is newer.
    #[test_case(BEFORE_THE_HASH ; "from_before_the_hash")]
    #[test_case(WIRE - 1 ; "a_lower_hash")]
    #[test_case(WIRE + 1 ; "a_higher_hash")]
    fn a_client_of_another_wire_is_refused(theirs: u64) {
        let asked = initialize_at(theirs);
        assert!(offered(&asked), "{LEFT_WITHOUT_A_WORD}");
        assert_ne!(wire(&initialize()), Some(theirs));
        assert!(refusal(&asked).contains(ANOTHER_WIRE));
        assert!(check_initialized(&initialize(), PEER, WAYS_OUT).is_ok());
    }

    /// One of each type of this module, which no snapshot has. A new one joins here. Written
    /// without a `Value`, whose order of keys depends on the features of the build.
    fn samples() -> Vec<serde_json::Result<String>> {
        let subscription = || SubscriptionId(MESSAGE.into());
        let subscriber = Subscriber {
            asks: AskKinds::default(),
            client: ClientInfo {
                name: AGENT_NAME.into(),
                version: String::new(),
                kind: ClientKind::Tui,
            },
        };
        vec![
            to_string(&SendParams {
                subscription: subscription(),
                key: CommandKey(MESSAGE.into()),
                command: Command::EndInput,
            }),
            to_string(&Subscribe {
                stream: 1,
                request: SubscribeRequest {
                    session: SessionId(MESSAGE.into()),
                    subscriber,
                    resume: None,
                    rebind: None,
                },
            }),
            to_string(&Subscribed {
                id: subscription(),
                epoch: LogEpoch(MESSAGE.into()),
                resumed: true,
            }),
            to_string(&Detach {
                subscription: subscription(),
            }),
            to_string(&Session {
                session: SessionId(MESSAGE.into()),
            }),
            to_string(&Done {}),
            to_string(&Listed {
                sessions: Vec::new(),
            }),
            to_string(&Event {
                stream: 1,
                sequenced: (),
            }),
            to_string(&Tagged { stream: 1 }),
            to_string(&Opening {
                terminal: 1,
                subscription: subscription(),
                open: OpenTerminal {
                    program: TerminalProgram::Shell,
                    term: String::new(),
                    size: TerminalSize {
                        rows: 1,
                        columns: 1,
                    },
                },
            }),
            to_string(&Piece {
                terminal: 1,
                piece: Bytes(Vec::new()),
            }),
            to_string(&Exited { code: 1 }),
        ]
    }

    /// Fails with the line to paste.
    #[test]
    fn the_wire_is_the_hash_of_its_schema() {
        // The header names what made the snapshot. Read by line, as git may end them otherwise.
        let schema = SCHEMA.lines().skip(1);
        let schema = schema.skip_while(|line| *line != END_OF_HEADER);
        let methods = [
            INFO,
            OPEN,
            LIST,
            SEND,
            SUBSCRIBE,
            DETACH,
            CLOSE,
            DELETE,
            FILES,
            TRUST,
            DROP,
            EVENT,
            END,
            TERMINAL,
            TERMINAL_INPUT,
            TERMINAL_OUTPUT,
        ];
        let samples: Vec<String> = samples().into_iter().map(Result::unwrap).collect();
        let numbers = format!("{API_ERROR} {LOG_FORMAT_VERSION}");
        let said: Vec<&str> = schema
            .chain(methods)
            .chain(samples.iter().map(String::as_str))
            .chain([&*numbers, MEANING])
            .collect();

        let hash = fnv1a_64(said.join("\n").as_bytes());

        assert!(
            WIRE == hash,
            "the wire changed. In maki-acp/src/native/mod.rs set\npub(crate) const WIRE: u64 = {hash:#018x};"
        );
    }
}
