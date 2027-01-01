//! The one terminal of a client on the native wire. It lives as long as the request that opened
//! it, which is answered with the exit code. So whatever ends that request hangs the terminal up:
//! a client that cancels it or is back on another link, a lost link, or the end of the host.
//!
//! Every piece is a request too, answered once the other end took it, and only a few go ahead of
//! their answers. So an end that does not read stops the other one, and the events of the
//! sessions never wait behind more than those few.

use std::collections::VecDeque;
use std::pin::pin;
use std::sync::{Arc, Mutex};

use maki_protocol::{
    ApiError, Bytes, OpenTerminal, SessionApi, SubscriptionId, Terminal, TerminalEnd,
    TerminalInput, TerminalOutput,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio_util::sync::CancellationToken;

use super::{Done, StreamTag, TERMINAL, TERMINAL_INPUT, TERMINAL_OUTPUT, rpc_error};
use crate::connection::{Connection, Request, Responder, ResponseFuture, lock};
use crate::front::parse;
use crate::pump::encode;
use crate::remote_host::{read, request};

/// Times what one read of a terminal has at most, 4 KiB, this is what a slow link carries ahead
/// of an event.
const PIECES_AHEAD: usize = 8;

#[derive(Serialize, Deserialize)]
pub(crate) struct Opening {
    /// Of the numbers of the streams, so a late piece never gets into the next terminal.
    pub(crate) terminal: StreamTag,
    pub(crate) subscription: SubscriptionId,
    pub(crate) open: OpenTerminal,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Piece<T> {
    pub(crate) terminal: StreamTag,
    pub(crate) piece: T,
}

/// The answer to an [`Opening`].
#[derive(Serialize, Deserialize)]
pub(crate) struct Exited {
    pub(crate) code: i32,
}

type Arrived<T> = (T, Responder);

/// Where the pieces of the terminal of a connection arrive. Any for another one are refused. So
/// are all from the first on that was sent without waiting, and the terminal is over.
pub(crate) struct Inlet<T>(Mutex<Option<(StreamTag, Sender<Arrived<T>>)>>);

impl<T> Default for Inlet<T> {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl<T: DeserializeOwned> Inlet<T> {
    /// In place of the terminal before, whose pieces end.
    fn open(&self, terminal: StreamTag) -> Receiver<Arrived<T>> {
        let (pieces, arrived) = channel(PIECES_AHEAD);
        *lock(&self.0) = Some((terminal, pieces));
        arrived
    }

    /// The pieces end behind those that are here.
    fn close(&self, terminal: StreamTag) {
        lock(&self.0).take_if(|(open, _)| *open == terminal);
    }

    /// Runs on the connection's reader. Dropping a responder refuses the piece.
    pub(crate) fn take(&self, request: Request) {
        let Request {
            params, responder, ..
        } = request;
        let Piece { terminal, piece } = match parse(params) {
            Ok(piece) => piece,
            Err(e) => return responder.respond(Err(e)),
        };
        let mut open = lock(&self.0);
        if let Some((tag, pieces)) = &*open
            && *tag == terminal
            && let Err(TrySendError::Full(_)) = pieces.try_send((piece, responder))
        {
            *open = None;
        }
    }
}

/// Sends the pieces one way.
struct Outlet<'a> {
    conn: &'a Connection,
    method: &'static str,
    terminal: StreamTag,
    ahead: VecDeque<ResponseFuture>,
}

impl<'a> Outlet<'a> {
    fn new(conn: &'a Connection, method: &'static str, terminal: StreamTag) -> Self {
        Self {
            conn,
            method,
            terminal,
            ahead: VecDeque::new(),
        }
    }

    /// Waits while the other end has too many. A refusal is no matter: the end follows.
    async fn send(&mut self, piece: impl Serialize) {
        if self.ahead.len() == PIECES_AHEAD
            && let Some(first) = self.ahead.pop_front()
        {
            let _ = first.await;
        }
        let terminal = self.terminal;
        let sent = request(self.conn, self.method, Piece { terminal, piece });
        self.ahead.extend(sent.ok());
    }
}

/// On a host, until the client `left` the connection at the latest. Runs on the connection's
/// reader, so the input has its place ahead of the next message.
pub(super) fn open(
    host: Arc<dyn SessionApi>,
    conn: Connection,
    inlet: &Inlet<TerminalInput>,
    left: &CancellationToken,
    request: Request,
) {
    let Request {
        params, responder, ..
    } = request;
    let opening: Opening = match parse(params) {
        Ok(opening) => opening,
        Err(e) => return responder.respond(Err(e)),
    };
    let typed = inlet.open(opening.terminal);
    let gone = left.child_token();
    let cancelled = gone.clone();
    responder.on_cancel(move || cancelled.cancel());
    tokio::spawn(async move {
        // Dropping the relay drops both ends of the terminal, which the host takes for a hangup.
        let ended = tokio::select! {
            () = gone.cancelled() => return,
            ended = relay(&*host, &conn, opening, typed) => ended,
        };
        let answer = ended.map_err(|e| rpc_error(&e));
        responder.respond(answer.and_then(|code| encode(Exited { code })));
    });
}

/// Both ways at once, since each can wait for the other.
async fn relay(
    host: &dyn SessionApi,
    conn: &Connection,
    opening: Opening,
    mut typed: Receiver<Arrived<TerminalInput>>,
) -> Result<i32, ApiError> {
    let Opening {
        terminal,
        subscription,
        open,
    } = opening;
    let Terminal { input, mut output } = host.terminal(&subscription, open).await?;
    let printing = async {
        let mut outlet = Outlet::new(conn, TERMINAL_OUTPUT, terminal);
        while let Some(said) = output.recv().await {
            match said {
                TerminalOutput::Printed(bytes) => outlet.send(bytes).await,
                TerminalOutput::Ended(ended) => return ended,
            }
        }
        Err(Terminal::hung_up())
    };
    let typing = async {
        while let Some((piece, taken)) = typed.recv().await {
            // What comes too late for the shell is no reason to cut its last words.
            let _ = input.send(piece).await;
            taken.respond(encode(Done {}));
        }
    };
    tokio::select! {
        ended = printing => ended,
        // The client opened another one, or sent more at once than it may.
        () = typing => Err(Terminal::hung_up()),
    }
}

/// On a client, until the host answers `opening` or the caller drops the terminal of `end`, which
/// cancels the request.
pub(crate) async fn follow(
    conn: Connection,
    inlet: Arc<Inlet<Bytes>>,
    opening: Opening,
    end: TerminalEnd,
) {
    let TerminalEnd { mut input, output } = end;
    let terminal = opening.terminal;
    let mut printed = inlet.open(terminal);
    let asked = request(&conn, TERMINAL, opening);
    let ending = async {
        let ended = match asked {
            Ok(asked) => read::<Exited>(TERMINAL, asked.await),
            Err(e) => Err(e),
        };
        // All output was sent ahead of the answer, so it is here.
        inlet.close(terminal);
        ended.map(|Exited { code }| code)
    };
    let mut printing = pin!(async {
        while let Some((bytes, taken)) = printed.recv().await {
            if output.send(TerminalOutput::Printed(bytes)).await.is_ok() {
                taken.respond(encode(Done {}));
            }
        }
    });
    let showing = async {
        tokio::select! {
            ended = ending => {
                printing.as_mut().await;
                ended
            }
            // The host sent more at once than it may.
            () = printing.as_mut() => Err(Terminal::hung_up()),
        }
    };
    let typing = async {
        let mut outlet = Outlet::new(&conn, TERMINAL_INPUT, terminal);
        while let Some(piece) = input.recv().await {
            outlet.send(piece).await;
        }
    };
    tokio::select! {
        ended = showing => {
            let _ = output.send(TerminalOutput::Ended(ended)).await;
        }
        () = typing => inlet.close(terminal),
        // The input can wait for a shell that reads nothing.
        () = output.closed() => inlet.close(terminal),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use maki_protocol::{TerminalProgram, TerminalSize};
    use serde_json::json;
    use tokio::time::timeout;

    use super::*;
    use crate::connection::{ERROR, Handler, METHOD};
    use crate::testing::{connect, request as request_line};

    const NAME: &str = "terminal-tests";
    const TAG: StreamTag = 1;
    const PRINTED: &[u8] = b"x";
    /// What the terminal, its follower and the inlet hold together is less.
    const FLOOD: usize = 4 * PIECES_AHEAD;
    const HANG_GUARD: Duration = Duration::from_secs(60);
    const HUNG: &str = "a terminal of a host that floods it goes on";

    struct Takes(Arc<Inlet<Bytes>>);

    impl Handler for Takes {
        fn request(&self, request: Request) -> Option<Request> {
            self.0.take(request);
            None
        }
    }

    /// The host may be no maki at all. This one waits for no answer, and nobody reads here yet.
    #[tokio::test(start_paused = true)]
    async fn a_host_that_sends_without_waiting_is_hung_up_on() {
        let inlet = Arc::new(Inlet::default());
        let takes = Takes(Arc::clone(&inlet));
        let (conn, mut host) = connect(|_| takes);
        let opening = Opening {
            terminal: TAG,
            subscription: SubscriptionId(NAME.into()),
            open: OpenTerminal {
                program: TerminalProgram::Shell,
                term: NAME.into(),
                size: TerminalSize {
                    rows: 1,
                    columns: 1,
                },
            },
        };
        let (mut terminal, end) = Terminal::pair();
        tokio::spawn(follow(conn, inlet, opening, end));
        assert_eq!(host.recv().await[METHOD], TERMINAL);

        for id in 0..FLOOD {
            let piece = Piece {
                terminal: TAG,
                piece: Bytes(PRINTED.into()),
            };
            let piece = encode(piece).unwrap();
            let sent = request_line(json!(id), TERMINAL_OUTPUT, piece);
            host.send(&sent).await;
        }
        // The first refusal. The first answers can come ahead of it.
        let refused = async { while host.recv().await.get(ERROR).is_none() {} };
        timeout(HANG_GUARD, refused).await.expect(HUNG);

        let ended = async {
            loop {
                match terminal.output.recv().await {
                    Some(TerminalOutput::Printed(_)) => {}
                    end => return end,
                }
            }
        };
        let ended = timeout(HANG_GUARD, ended).await.expect(HUNG);
        assert_eq!(ended, Some(TerminalOutput::Ended(Err(Terminal::hung_up()))));
    }
}
