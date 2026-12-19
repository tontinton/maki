//! Picks the frontend of a client connection by the protocol version its
//! `initialize` asks for. Until [`V2_ENABLED`], a client asking for v2 gets
//! v1, which ACP lets an agent answer with when it lacks the version asked.

use std::sync::Mutex;

use serde_json::Value;

use crate::connection::{Handler, Notification, Request, RpcError, lock};
use crate::v2::{INITIALIZE, PROTOCOL_VERSION, V2_ENABLED};
/// The first version the v2 frontend serves. A client asking for a newer
/// one gets v2 too, and decides whether it speaks it.
const FIRST_V2: u64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Version {
    V1,
    V2,
}

struct Choice {
    version: Version,
    /// Set by the first request other than `initialize`.
    fixed: bool,
}

/// Each `initialize` picks the frontend again until another request fixes
/// the last pick. A client that never initializes gets v1, as it always did.
pub(crate) struct Negotiated<A, B> {
    v1: A,
    v2: B,
    choice: Mutex<Choice>,
}

impl<A: Handler, B: Handler> Negotiated<A, B> {
    pub(crate) fn new(v1: A, v2: B) -> Self {
        Self {
            v1,
            v2,
            choice: Mutex::new(Choice {
                version: Version::V1,
                fixed: false,
            }),
        }
    }

    fn route(&self, request: &Request) -> Version {
        let mut choice = lock(&self.choice);
        match request.method.as_str() {
            INITIALIZE if !choice.fixed => choice.version = requested(&request.params),
            INITIALIZE => {}
            _ => choice.fixed = true,
        }
        choice.version
    }
}

fn requested(params: &Value) -> Version {
    match params.get(PROTOCOL_VERSION).and_then(Value::as_u64) {
        Some(version) if V2_ENABLED && version >= FIRST_V2 => Version::V2,
        _ => Version::V1,
    }
}

impl<A: Handler, B: Handler> Handler for Negotiated<A, B> {
    fn request(&self, request: Request) -> Option<Request> {
        match self.route(&request) {
            Version::V1 => self.v1.request(request),
            Version::V2 => self.v2.request(request),
        }
    }

    fn notification(&self, notification: Notification) {
        let version = lock(&self.choice).version;
        match version {
            Version::V1 => self.v1.notification(notification),
            Version::V2 => self.v2.notification(notification),
        }
    }

    fn output_ended(&self) {
        self.v1.output_ended();
        self.v2.output_ended();
    }

    fn closed(&self, error: &RpcError) {
        self.v1.closed(error);
        self.v2.closed(error);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use test_case::test_case;

    use super::*;
    use crate::connection::RESULT;
    use crate::connection::test_support::{connect, request};

    const V1_FRONTEND: &str = "v1";
    const V2_FRONTEND: &str = "v2";
    /// Who serves a client asking for v2.
    const NEWEST_FRONTEND: &str = if V2_ENABLED { V2_FRONTEND } else { V1_FRONTEND };
    const SESSION_NEW: &str = "session/new";

    /// Answers every request with its own name.
    struct Named(&'static str);

    impl Handler for Named {
        fn request(&self, request: Request) -> Option<Request> {
            request.respond(Ok(json!(self.0)));
            None
        }
    }

    #[test_case(&[(INITIALIZE, Some(1))], &[V1_FRONTEND] ; "v1_initialize")]
    #[test_case(&[(INITIALIZE, Some(2))], &[NEWEST_FRONTEND] ; "v2_initialize")]
    #[test_case(&[(INITIALIZE, Some(3))], &[NEWEST_FRONTEND] ; "newer_than_v2_gets_the_newest")]
    #[test_case(&[(INITIALIZE, None)], &[V1_FRONTEND] ; "no_version_gets_v1")]
    #[test_case(&[(SESSION_NEW, None)], &[V1_FRONTEND] ; "no_initialize_gets_v1")]
    #[test_case(
        &[(INITIALIZE, Some(1)), (INITIALIZE, Some(2)), (SESSION_NEW, None)],
        &[V1_FRONTEND, NEWEST_FRONTEND, NEWEST_FRONTEND]
        ; "a_repeated_initialize_wins"
    )]
    #[test_case(
        &[(INITIALIZE, Some(2)), (SESSION_NEW, None), (INITIALIZE, Some(1))],
        &[NEWEST_FRONTEND, NEWEST_FRONTEND, NEWEST_FRONTEND]
        ; "another_request_fixes_the_pick"
    )]
    #[tokio::test]
    async fn requests_reach_the_frontend_initialize_picked(
        sent: &[(&str, Option<u64>)],
        served_by: &[&str],
    ) {
        let (_conn, mut peer) =
            connect(|_| Negotiated::new(Named(V1_FRONTEND), Named(V2_FRONTEND)));
        let mut answers = Vec::new();
        for (id, (method, version)) in sent.iter().enumerate() {
            let params =
                version.map_or_else(|| json!({}), |version| json!({ PROTOCOL_VERSION: version }));
            peer.send(&request(json!(id), method, params)).await;
            answers.push(peer.recv().await[RESULT].clone());
        }
        assert_eq!(
            answers,
            served_by.iter().map(|name| json!(name)).collect::<Vec<_>>()
        );
    }
}
