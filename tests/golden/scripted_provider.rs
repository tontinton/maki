//! A loopback stand-in for the Anthropic Messages API. Each
//! `POST /v1/messages` gets the next scripted turn, so the real binary runs
//! end to end with no network and no production hook: the built-in
//! `anthropic` provider is pointed here through `ANTHROPIC_BASE_URL`. Any other
//! request, like a model listing, gets a 404 and leaves the script alone.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Value, json};

use crate::harness::HANG_GUARD;

const LOOPBACK: &str = "127.0.0.1:0";
const MESSAGES_PATH: &str = "/v1/messages";
const POST: &str = "POST";
const QUERY_START: char = '?';
const CONTENT_LENGTH: &str = "content-length";
const SSE_CONTENT_TYPE: &str = "text/event-stream";
const JSON_CONTENT_TYPE: &str = "application/json";
const OK: u16 = 200;
const BAD_REQUEST: u16 = 400;
const NOT_FOUND: u16 = 404;
const MESSAGE_ID: &str = "msg_golden";
pub const INPUT_TOKENS: u64 = 120;
const OUTPUT_TOKENS: u64 = 30;
const END_TURN: &str = "end_turn";
const TOOL_USE: &str = "tool_use";
const SCRIPT_EXHAUSTED: &str = "golden: the script has no turn left for this request";
const NOT_SCRIPTED: &str = "golden: only POST /v1/messages is scripted";
const BIND_FAILED: &str = "cannot bind the scripted provider";
const DRAIN_BUFFER: usize = 1024;
const NEVER_REQUESTED: &str = "the gated request never reached the provider";

/// One answer to one model request. The stop reason follows from the kind:
/// text ends the turn, a tool call asks for its result.
pub enum Turn {
    Text(&'static str),
    Tool {
        id: &'static str,
        name: &'static str,
        input: Value,
    },
    /// Streams the text, then holds the response open until the client hangs
    /// up, so a cancel lands mid-stream.
    Stall(&'static str),
    /// A non-retryable API error.
    Fail(&'static str),
    /// Says the request came, then answers as `then` once the test opens
    /// the gate, so the test acts while the run waits on the model.
    Gated {
        gate: Gate,
        then: Box<Turn>,
    },
}

/// The provider's side of a gate.
pub struct Gate {
    arrived: Sender<()>,
    opened: Receiver<()>,
}

impl Gate {
    /// A test that let go of its side never opens it, so the turn goes on.
    fn pass(self) {
        let _ = self.arrived.send(());
        let _ = self.opened.recv();
    }
}

/// The test's side of a gate.
pub struct GateKeeper {
    arrived: Receiver<()>,
    opened: Sender<()>,
}

impl GateKeeper {
    pub fn await_request(&self) {
        self.arrived
            .recv_timeout(HANG_GUARD)
            .expect(NEVER_REQUESTED);
    }

    pub fn open(&self) {
        let _ = self.opened.send(());
    }
}

pub fn gate() -> (Gate, GateKeeper) {
    let (arrived, arrival) = channel();
    let (open, opened) = channel();
    let gate = Gate { arrived, opened };
    let keeper = GateKeeper {
        arrived: arrival,
        opened: open,
    };
    (gate, keeper)
}

impl Turn {
    pub fn tool(id: &'static str, name: &'static str, input: Value) -> Self {
        Self::Tool { id, name, input }
    }
}

struct Script {
    turns: VecDeque<Turn>,
    requests: Vec<Value>,
}

pub struct ScriptedProvider {
    origin: String,
    script: Arc<Mutex<Script>>,
}

impl ScriptedProvider {
    /// The server thread is detached and lives as long as the test process.
    pub fn start(turns: Vec<Turn>) -> Self {
        let listener = TcpListener::bind(LOOPBACK).expect(BIND_FAILED);
        let origin = format!("http://{}", listener.local_addr().expect(BIND_FAILED));
        let script = Arc::new(Mutex::new(Script {
            turns: turns.into(),
            requests: Vec::new(),
        }));
        let shared = Arc::clone(&script);
        thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let script = Arc::clone(&shared);
                thread::spawn(move || answer(stream, &script));
            }
        });
        Self { origin, script }
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// The body of each scripted request, in arrival order.
    pub fn requests(&self) -> Vec<Value> {
        self.script.lock().unwrap().requests.clone()
    }
}

struct Request {
    method: String,
    path: String,
    body: Value,
}

fn answer(stream: TcpStream, script: &Mutex<Script>) {
    let Ok(read_half) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_half);
    let Some(request) = read_request(&mut reader) else {
        return;
    };
    let scripted =
        request.method == POST && request.path.split(QUERY_START).next() == Some(MESSAGES_PATH);
    if !scripted {
        respond(
            &stream,
            NOT_FOUND,
            JSON_CONTENT_TYPE,
            &error_body(NOT_SCRIPTED),
        );
        return;
    }
    let model = request.body["model"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let turn = {
        let mut script = script.lock().unwrap();
        script.requests.push(request.body);
        script.turns.pop_front()
    };
    let turn = match turn {
        Some(Turn::Gated { gate, then }) => {
            gate.pass();
            Some(*then)
        }
        turn => turn,
    };
    let (status, content_type, body) = match turn {
        Some(Turn::Text(text)) => (
            OK,
            SSE_CONTENT_TYPE,
            reply(
                &model,
                json!({"type": "text", "text": ""}),
                json!({"type": "text_delta", "text": text}),
                END_TURN,
            ),
        ),
        Some(Turn::Tool { id, name, input }) => (
            OK,
            SSE_CONTENT_TYPE,
            reply(
                &model,
                json!({"type": "tool_use", "id": id, "name": name, "input": {}}),
                json!({"type": "input_json_delta", "partial_json": input.to_string()}),
                TOOL_USE,
            ),
        ),
        Some(Turn::Stall(text)) => {
            stall(&stream, &model, text);
            drain(&mut reader);
            return;
        }
        Some(Turn::Fail(message)) => (BAD_REQUEST, JSON_CONTENT_TYPE, error_body(message)),
        Some(Turn::Gated { .. }) | None => {
            (BAD_REQUEST, JSON_CONTENT_TYPE, error_body(SCRIPT_EXHAUSTED))
        }
    };
    respond(&stream, status, content_type, &body);
}

fn read_request(reader: &mut impl BufRead) -> Option<Request> {
    let mut start = String::new();
    reader.read_line(&mut start).ok()?;
    let mut parts = start.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();

    let mut length = 0;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).ok()?;
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.trim().eq_ignore_ascii_case(CONTENT_LENGTH)
        {
            length = value.trim().parse().ok()?;
        }
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        path,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    })
}

/// The client may already have hung up, which is no failure of the script.
fn respond(mut stream: &TcpStream, status: u16, content_type: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 {status} Golden\r\ncontent-type: {content_type}\r\n{CONTENT_LENGTH}: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(body.as_bytes()))
        .and_then(|()| stream.flush());
}

/// No length, so the body only ends when one side closes the connection.
fn stall(mut stream: &TcpStream, model: &str, text: &str) {
    let head = format!(
        "HTTP/1.1 {OK} Golden\r\ncontent-type: {SSE_CONTENT_TYPE}\r\nconnection: close\r\n\r\n"
    );
    let events = sse(&[
        message_start(model),
        block_start(json!({"type": "text", "text": ""})),
        block_delta(json!({"type": "text_delta", "text": text})),
    ]);
    let _ = stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(events.as_bytes()))
        .and_then(|()| stream.flush());
}

fn drain(reader: &mut impl Read) {
    let mut buffer = [0; DRAIN_BUFFER];
    while reader.read(&mut buffer).is_ok_and(|read| read > 0) {}
}

/// One content block per turn, streamed as a single delta, so no client-side
/// chunking can make two runs differ.
fn reply(model: &str, block: Value, delta: Value, stop_reason: &str) -> String {
    sse(&[
        message_start(model),
        block_start(block),
        block_delta(delta),
        json!({"type": "content_block_stop", "index": 0}),
        json!({
            "type": "message_delta",
            "delta": {"stop_reason": stop_reason},
            "usage": {"output_tokens": OUTPUT_TOKENS},
        }),
        json!({"type": "message_stop"}),
    ])
}

fn message_start(model: &str) -> Value {
    json!({
        "type": "message_start",
        "message": {
            "id": MESSAGE_ID,
            "type": "message",
            "role": "assistant",
            "model": model,
            "content": [],
            "stop_reason": null,
            "usage": {"input_tokens": INPUT_TOKENS, "output_tokens": 0},
        },
    })
}

fn block_start(block: Value) -> Value {
    json!({"type": "content_block_start", "index": 0, "content_block": block})
}

fn block_delta(delta: Value) -> Value {
    json!({"type": "content_block_delta", "index": 0, "delta": delta})
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| {
            let name = event["type"].as_str().unwrap_or_default();
            format!("event: {name}\ndata: {event}\n\n")
        })
        .collect()
}

fn error_body(message: &str) -> String {
    json!({
        "type": "error",
        "error": {"type": "invalid_request_error", "message": message},
    })
    .to_string()
}
