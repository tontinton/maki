//! One terminal on the machine of a host, for one client. It is beside the log of the session, so
//! nobody else sees it and nothing of it is kept or told again.

use base64::engine::general_purpose::STANDARD;
use base64::{DecodeError, Engine};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{Receiver, Sender, channel};

use crate::session::ApiError;

/// What may wait on each way. Whoever does not read holds up the other side soon, and what he
/// stops with Ctrl+C ends soon too.
const PIECES_AHEAD: usize = 8;
const HUNG_UP: &str = "the terminal was hung up";

/// What a client opens. It picks a program and never names one, so no bug in front of this makes
/// it a command of somebody else's choice.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenTerminal {
    pub program: TerminalProgram,
    /// The `TERM` of the client.
    pub term: String,
    pub size: TerminalSize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalProgram {
    /// The login shell of the host's user.
    Shell,
    /// `maki auth login`, by the maki of the host. Once it went well the host looks at the
    /// logins anew, before it tells the end.
    Login,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TerminalSize {
    pub rows: u16,
    pub columns: u16,
}

/// As they are, in base64 on the wire, since no piece has to end with a character.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Bytes(pub Vec<u8>);

impl TryFrom<String> for Bytes {
    type Error = DecodeError;

    fn try_from(encoded: String) -> Result<Self, DecodeError> {
        STANDARD.decode(encoded).map(Self)
    }
}

impl From<Bytes> for String {
    fn from(bytes: Bytes) -> Self {
        STANDARD.encode(bytes.0)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TerminalInput {
    Keys { keys: Bytes },
    Size { size: TerminalSize },
}

#[derive(Debug, Clone, PartialEq)]
pub enum TerminalOutput {
    Printed(Bytes),
    /// The last one, with the exit code. Without it the host hung up.
    Ended(Result<i32, ApiError>),
}

/// The client's side. The host hangs up once either end of it is dropped.
pub struct Terminal {
    pub input: Sender<TerminalInput>,
    pub output: Receiver<TerminalOutput>,
}

/// The other side of a [`Terminal`].
pub struct TerminalEnd {
    pub input: Receiver<TerminalInput>,
    pub output: Sender<TerminalOutput>,
}

impl Terminal {
    pub fn pair() -> (Self, TerminalEnd) {
        let (type_in, input) = channel(PIECES_AHEAD);
        let (print, output) = channel(PIECES_AHEAD);
        let terminal = Self {
            input: type_in,
            output,
        };
        let end = TerminalEnd {
            input,
            output: print,
        };
        (terminal, end)
    }

    /// What a client says of output that ended without [`TerminalOutput::Ended`].
    pub fn hung_up() -> ApiError {
        ApiError::Internal {
            message: HUNG_UP.into(),
        }
    }
}
