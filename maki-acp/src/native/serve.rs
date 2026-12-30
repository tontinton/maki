//! One client's connection to a host, as the host's socket serves it. Nothing here knows of
//! the socket, so the tests run the same over pipes.

use std::sync::Arc;
use std::time::Duration;

use maki_protocol::{ApiError, SessionApi};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::frontend::{Native, Seats, frontend};
use super::{offered, rpc_error};
use crate::connection::{Connection, Handler, Notification, Request, RpcError};
use crate::front::INITIALIZE;

const CLIENT_PEER: &str = "a maki client";
const NOT_A_MAKI_CLIENT: &str = "this socket only takes maki clients on its session api. For an ACP client, run `maki acp --attach`";

/// How long the calls sent before the end of input have to be answered. One that hangs would
/// keep a client that is gone, and with it the host, for good.
const LAST_CALLS: Duration = Duration::from_secs(2);

/// Until the client's input ended and it got the answers it is owed, or until `stopping`.
/// Its streams are only dropped then, never detached (decision 4). `own` sees each request
/// first, and hands back what is for the session api. `seats` is one for all the clients of
/// `host`.
pub(crate) async fn serve(
    host: Arc<dyn SessionApi>,
    seats: Seats,
    reader: impl AsyncRead + Send + Unpin + 'static,
    writer: impl AsyncWrite + Send + Unpin + 'static,
    own: impl Fn(Request) -> Option<Request> + Send + 'static,
    stopping: &CancellationToken,
) {
    let mut native_writer = None;
    let conn = Connection::new(CLIENT_PEER, reader, writer, |conn| {
        let (native, writer) = frontend(host, seats, conn.clone());
        native_writer = Some(writer);
        Front { native, own }
    });
    let given_up = async {
        conn.closed().await;
        sleep(LAST_CALLS).await;
    };
    if let Some(writer) = native_writer {
        tokio::select! {
            () = writer.run() => {}
            () = stopping.cancelled() => {}
            () = given_up => warn!(limit = ?LAST_CALLS, "leaving calls of a client unanswered"),
        }
    }
    conn.close_and_flush().await;
    conn.give_up();
}

struct Front<F> {
    native: Native,
    own: F,
}

impl<F: Fn(Request) -> Option<Request> + Send + 'static> Handler for Front<F> {
    fn request(&self, request: Request) -> Option<Request> {
        if request.method == INITIALIZE && !offered(&request.params) {
            let refused = ApiError::Incompatible {
                message: NOT_A_MAKI_CLIENT.into(),
            };
            request.respond(Err(rpc_error(&refused)));
            return None;
        }
        self.native.request((self.own)(request)?)
    }

    fn notification(&self, notification: Notification) {
        self.native.notification(notification);
    }

    fn output_ended(&self) {
        self.native.output_ended();
    }

    fn closed(&self, error: &RpcError) {
        self.native.closed(error);
    }
}
