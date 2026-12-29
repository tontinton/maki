//! JSON-RPC 2.0 over newline-delimited JSON on any byte stream. The ACP
//! servers, the relay to project workers and the remote client all talk
//! through it, and it knows no ACP method but `$/cancel_request`.
//!
//! Everything the peer sends is handled in arrival order on one task: the
//! [`Handler`] sees requests and notifications, and answers resolve their
//! callers inline, so nothing the peer sent later overtakes them.
//!
//! The end of the peer's output fails the requests waiting on it, but writing
//! goes on until every handle is gone or [`Connection::close`] is called, so
//! answers and notifications produced after it still reach the peer.

use std::collections::HashMap;
use std::fmt;
use std::future::ready;
use std::io;
use std::mem;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use thiserror::Error;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
    ReadBuf, Take,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Notify, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

pub const CANCEL_REQUEST: &str = "$/cancel_request";
/// Why a peer went away when nothing better is known.
pub const CLOSED_OUTPUT: &str = "closed its output";
pub const PARSE_ERROR: i32 = -32700;
pub const INVALID_REQUEST: i32 = -32600;
pub const METHOD_NOT_FOUND: i32 = -32601;
pub const INVALID_PARAMS: i32 = -32602;
pub const INTERNAL_ERROR: i32 = -32603;
pub const REQUEST_CANCELLED: i32 = -32800;
/// A longer line is answered unparsed, or ends the connection. ACP prompts carry
/// their images inline, in base64.
pub const MAX_LINE_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const JSONRPC_VERSION: &str = "2.0";
pub(crate) const JSONRPC: &str = "jsonrpc";
pub(crate) const ID: &str = "id";
pub(crate) const METHOD: &str = "method";
pub(crate) const PARAMS: &str = "params";
pub(crate) const RESULT: &str = "result";
pub(crate) const ERROR: &str = "error";
pub(crate) const REQUEST_ID: &str = "requestId";
const NEWLINE: u8 = b'\n';
const NOT_JSON: &str = "invalid JSON";
const LINE_TOO_LONG: &str = "message longer than the line limit";
const NO_BATCHES: &str = "batches are not supported";
const METHOD_NOT_STRING: &str = "method is not a string";
const UNKNOWN_METHOD: &str = "method not found";
const CANCELLED: &str = "request cancelled";
const UNANSWERED: &str = "the request was dropped without an answer";
const MALFORMED_ERROR: &str = "the peer answered with a malformed error";
const EXPECTING_MESSAGE: &str = "a JSON-RPC message";

type Reply = Box<dyn FnOnce(Result<Value, RpcError>) + Send>;
type Callback = Box<dyn FnOnce() + Send>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Error)]
#[error("{message} (code {code})")]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(INTERNAL_ERROR, message)
    }

    pub fn cancelled() -> Self {
        Self::new(REQUEST_CANCELLED, CANCELLED)
    }
}

/// Called on the connection's reader, in arrival order, so it must not block.
pub trait Handler: Send + 'static {
    /// Returns the request back when it serves no such method, which answers
    /// it with `-32601`.
    fn request(&self, request: Request) -> Option<Request> {
        Some(request)
    }

    /// Unknown notifications are for the handler to ignore.
    fn notification(&self, _notification: Notification) {}

    /// The peer's output ended. Requests to the peer stay pending until
    /// [`Handler::closed`], which follows once the reason is known.
    fn output_ended(&self) {}

    /// The peer went away. Runs before the pending requests fail with `error`,
    /// so a caller that sees the failure also sees what the handler changed.
    fn closed(&self, _error: &RpcError) {}
}

pub struct Request {
    pub method: String,
    pub params: Value,
    pub responder: Responder,
}

impl Request {
    pub fn respond(self, result: Result<Value, RpcError>) {
        self.responder.respond(result);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Notification {
    pub method: String,
    pub params: Value,
}

/// Answers one request of the peer. Dropped unanswered, it answers `-32800`
/// if the peer cancelled the request and `-32603` otherwise.
pub struct Responder {
    id: Option<Value>,
    key: Arc<str>,
    inner: Arc<Inner>,
}

impl Responder {
    pub fn respond(mut self, result: Result<Value, RpcError>) {
        self.finish(result);
    }

    /// The id the peer sent the request under, until it is answered.
    pub fn id(&self) -> Option<&Value> {
        self.id.as_ref()
    }

    /// Runs `callback` once the peer cancels the request or goes away, or at
    /// once if that already happened. After the answer went out it never runs,
    /// unless a cancel arrived at the same moment.
    pub fn on_cancel(&self, callback: impl FnOnce() + Send + 'static) {
        self.inner.on_cancel(&self.key, Box::new(callback));
    }

    fn finish(&mut self, result: Result<Value, RpcError>) {
        let Some(id) = self.id.take() else {
            return;
        };
        lock(&self.inner.inbound).remove(&self.key);
        self.inner.write(&response(id, result));
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        if self.id.is_none() {
            return;
        }
        let cancelled = lock(&self.inner.inbound)
            .get(&self.key)
            .is_some_and(|inbound| inbound.cancelled);
        let error = match cancelled {
            true => RpcError::cancelled(),
            false => RpcError::internal(UNANSWERED),
        };
        self.finish(Err(error));
    }
}

/// Resolves with the peer's answer. Dropped before that, it sends the peer
/// `$/cancel_request` and ignores the late answer.
pub struct ResponseFuture {
    id: i64,
    answer: oneshot::Receiver<Result<Value, RpcError>>,
    inner: Arc<Inner>,
}

impl Future for ResponseFuture {
    type Output = Result<Value, RpcError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.answer)
            .poll(cx)
            .map(|answer| answer.unwrap_or_else(|_| Err(RpcError::internal(UNANSWERED))))
    }
}

/// An answered request is no longer pending, so this sends nothing.
impl Drop for ResponseFuture {
    fn drop(&mut self) {
        self.inner.abandon(self.id);
    }
}

#[derive(Default)]
struct Inbound {
    cancelled: bool,
    on_cancel: Vec<Callback>,
}

enum Outgoing {
    Open(HashMap<i64, Reply>),
    Closed(RpcError),
}

struct Inner {
    /// Names the peer in errors, e.g. "the maki agent for /src/app".
    name: String,
    /// Unbounded, so a handler or a lock holder never waits on a slow peer.
    /// The host bounds it by dropping a subscriber that falls too far behind
    /// (`maki-protocol/DECISIONS.md`), once a frontend stops reading its
    /// streams at [`Connection::below`].
    out: UnboundedSender<String>,
    backlog: Arc<Backlog>,
    last_moved: LastMoved,
    next_id: AtomicI64,
    outgoing: Mutex<Outgoing>,
    /// Requests of the peer not answered yet, keyed by their id's JSON.
    inbound: Mutex<HashMap<Arc<str>, Inbound>>,
    closing: CancellationToken,
    closed: CancellationToken,
    /// Ends reading at once, for a peer that went quiet without ending its
    /// output.
    given_up: CancellationToken,
    /// Cancelled once the writer is done: everything queued before
    /// [`Connection::close`] is written and the output shut, or the peer
    /// stopped reading.
    flushed: CancellationToken,
}

/// What `out` holds: bytes queued and not written to the peer yet.
#[derive(Default)]
struct Backlog {
    bytes: AtomicUsize,
    written: Notify,
}

/// When a byte last went either way, inside a line too, so one long line on
/// a slow link shows as progress.
#[derive(Clone)]
struct LastMoved(Arc<Mutex<Instant>>);

impl LastMoved {
    fn now() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn note(&self, bytes: usize) {
        if bytes > 0 {
            *lock(&self.0) = Instant::now();
        }
    }
}

/// One half of the peer's stream, noting each byte it moves.
struct Noted<T> {
    half: T,
    last_moved: LastMoved,
}

impl<T: AsyncRead + Unpin> AsyncRead for Noted<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.half).poll_read(cx, buf);
        self.last_moved.note(buf.filled().len() - before);
        polled
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Noted<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let polled = Pin::new(&mut self.half).poll_write(cx, buf);
        if let Poll::Ready(Ok(written)) = polled {
            self.last_moved.note(written);
        }
        polled
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.half).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.half).poll_shutdown(cx)
    }
}

impl Inner {
    fn write(&self, message: &Value) {
        self.write_line(message.to_string());
    }

    fn write_line(&self, mut line: String) {
        line.push('\n');
        self.backlog.bytes.fetch_add(line.len(), Ordering::AcqRel);
        let _ = self.out.send(line);
    }

    fn reject(&self, id: Value, code: i32, message: &str) {
        self.write(&response(id, Err(RpcError::new(code, message))));
    }

    fn call(&self, method: &str, params: Value, reply: Reply) -> i64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut outgoing = lock(&self.outgoing);
        match &mut *outgoing {
            Outgoing::Open(pending) => {
                pending.insert(id, reply);
                self.write(&message(Some(id.into()), method, params));
            }
            Outgoing::Closed(error) => {
                let error = error.clone();
                drop(outgoing);
                reply(Err(error));
            }
        }
        id
    }

    fn settle(&self, id: &Value, answer: Result<Value, RpcError>) {
        let reply = match (&mut *lock(&self.outgoing), outgoing_id(id)) {
            (Outgoing::Open(pending), Some(id)) => pending.remove(&id),
            _ => None,
        };
        let Some(reply) = reply else {
            debug!(peer = %self.name, %id, "answer for no pending request");
            return;
        };
        reply(answer);
    }

    fn send_cancel(&self, id: i64) {
        self.write(&message(None, CANCEL_REQUEST, json!({ REQUEST_ID: id })));
    }

    fn abandon(&self, id: i64) {
        let pending = match &mut *lock(&self.outgoing) {
            Outgoing::Open(pending) => pending.remove(&id),
            Outgoing::Closed(_) => None,
        };
        if pending.is_some() {
            self.send_cancel(id);
        }
    }

    fn accept(self: &Arc<Self>, handler: &impl Handler, id: Value, method: String, params: Value) {
        let key: Arc<str> = id.to_string().into();
        lock(&self.inbound).insert(Arc::clone(&key), Inbound::default());
        let responder = Responder {
            id: Some(id),
            key,
            inner: Arc::clone(self),
        };
        let request = Request {
            method,
            params,
            responder,
        };
        if let Some(request) = handler.request(request) {
            let error = RpcError::new(
                METHOD_NOT_FOUND,
                format!("{UNKNOWN_METHOD}: {}", request.method),
            );
            request.respond(Err(error));
        }
    }

    fn on_cancel(&self, key: &str, callback: Callback) {
        let mut inbound = lock(&self.inbound);
        let Some(entry) = inbound.get_mut(key) else {
            return;
        };
        if !entry.cancelled {
            entry.on_cancel.push(callback);
            return;
        }
        drop(inbound);
        callback();
    }

    /// Unknown and answered ids are ignored, as ACP requires.
    fn cancel_inbound(&self, id: Option<&Value>) {
        let Some(key) = id.map(Value::to_string) else {
            debug!(peer = %self.name, "cancel_request without a requestId");
            return;
        };
        let callbacks = match lock(&self.inbound).get_mut(key.as_str()) {
            Some(entry) => {
                entry.cancelled = true;
                mem::take(&mut entry.on_cancel)
            }
            None => return,
        };
        callbacks.into_iter().for_each(|callback| callback());
    }

    fn shut(&self, error: &RpcError) {
        let pending =
            match mem::replace(&mut *lock(&self.outgoing), Outgoing::Closed(error.clone())) {
                Outgoing::Open(pending) => pending,
                Outgoing::Closed(_) => HashMap::new(),
            };
        for reply in pending.into_values() {
            reply(Err(error.clone()));
        }
        let callbacks: Vec<Callback> = lock(&self.inbound)
            .values_mut()
            .flat_map(|entry| {
                entry.cancelled = true;
                mem::take(&mut entry.on_cancel)
            })
            .collect();
        callbacks.into_iter().for_each(|callback| callback());
    }
}

/// A cheap handle: clones talk to the same peer.
#[derive(Clone)]
pub struct Connection {
    inner: Arc<Inner>,
}

impl Connection {
    /// `name` names the peer in the error every pending request fails with
    /// once it goes away. `handler` gets the connection, so it can keep a clone.
    pub fn new<H: Handler>(
        name: impl Into<String>,
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
        handler: impl FnOnce(&Self) -> H,
    ) -> Self {
        Self::with_exit(
            name,
            reader,
            writer,
            ready(CLOSED_OUTPUT.to_owned()),
            handler,
        )
    }

    /// Like [`Connection::new`], but `exit` says why the peer went away, such
    /// as a process's exit status. It is awaited once the peer's output ends.
    pub fn with_exit<H: Handler>(
        name: impl Into<String>,
        reader: impl AsyncRead + Send + Unpin + 'static,
        writer: impl AsyncWrite + Send + Unpin + 'static,
        exit: impl Future<Output = String> + Send + 'static,
        handler: impl FnOnce(&Self) -> H,
    ) -> Self {
        let (out, lines) = unbounded_channel();
        let backlog = Arc::new(Backlog::default());
        let last_moved = LastMoved::now();
        let reader = Noted {
            half: reader,
            last_moved: last_moved.clone(),
        };
        let writer = Noted {
            half: writer,
            last_moved: last_moved.clone(),
        };
        let conn = Self {
            inner: Arc::new(Inner {
                name: name.into(),
                out,
                backlog: Arc::clone(&backlog),
                last_moved,
                next_id: AtomicI64::new(0),
                outgoing: Mutex::new(Outgoing::Open(HashMap::new())),
                inbound: Mutex::default(),
                closing: CancellationToken::new(),
                closed: CancellationToken::new(),
                given_up: CancellationToken::new(),
                flushed: CancellationToken::new(),
            }),
        };
        let handler = handler(&conn);
        tokio::spawn(write_lines(
            writer,
            lines,
            backlog,
            conn.inner.closing.clone(),
            conn.inner.flushed.clone(),
        ));
        tokio::spawn(read_lines(Arc::clone(&conn.inner), reader, handler, exit));
        conn
    }

    /// Sent at once. The future only waits for the answer.
    pub fn request(&self, method: &str, params: Value) -> ResponseFuture {
        let (tx, answer) = oneshot::channel();
        let id = self.inner.call(
            method,
            params,
            Box::new(move |result| {
                let _ = tx.send(result);
            }),
        );
        ResponseFuture {
            id,
            answer,
            inner: Arc::clone(&self.inner),
        }
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.inner.write(&message(None, method, params));
    }

    /// [`Connection::notify`], unless a peer like this one would skip the line for its
    /// length. Then nothing is sent, and the length comes back.
    pub(crate) fn notify_in_a_line(&self, method: &str, params: Value) -> Result<(), usize> {
        let line = message(None, method, params).to_string();
        if line.len() > MAX_LINE_BYTES {
            return Err(line.len());
        }
        self.inner.write_line(line);
        Ok(())
    }

    /// Resolves once fewer than `budget` bytes wait to be written to the
    /// peer. A peer that stopped reading never lets it resolve.
    pub(crate) async fn below(&self, budget: usize) {
        let backlog = &self.inner.backlog;
        loop {
            let written = backlog.written.notified();
            if backlog.bytes.load(Ordering::Acquire) < budget {
                return;
            }
            written.await;
        }
    }

    /// [`Connection::below`], or the peer left, which makes no room any more.
    pub(crate) async fn below_or_gone(&self, budget: usize) {
        tokio::select! {
            () = self.below(budget) => {}
            () = self.closed() => {}
            () = self.inner.flushed.cancelled() => {}
        }
    }

    /// When a byte last went to or came from the peer.
    pub(crate) fn last_moved(&self) -> Instant {
        *lock(&self.inner.last_moved.0)
    }

    /// Sends a request of another connection's peer on to this one, under an
    /// id of this connection. The answer goes back through the request's
    /// responder right after `on_response` saw it, both on this connection's
    /// reader, so nothing this peer sends later overtakes it.
    ///
    /// A `$/cancel_request` for the original is passed on for the forwarded
    /// request, and nothing more. This peer still answers, for example a
    /// prompt with `stopReason: cancelled`, and that answer goes back as is.
    pub fn forward(
        &self,
        request: Request,
        on_response: impl FnOnce(&Result<Value, RpcError>) + Send + 'static,
    ) {
        let Request {
            method,
            params,
            responder,
        } = request;
        let origin = Arc::clone(&responder.inner);
        let key = Arc::clone(&responder.key);
        let id = self.inner.call(
            &method,
            params,
            Box::new(move |result| {
                on_response(&result);
                responder.respond(result);
            }),
        );
        let target = Arc::clone(&self.inner);
        origin.on_cancel(&key, Box::new(move || target.send_cancel(id)));
    }

    /// Ends the output once what is queued is written, so the peer reads end
    /// of input.
    pub fn close(&self) {
        self.inner.closing.cancel();
    }

    /// Gives up on a peer that stopped answering: reading ends at once, as
    /// if its output had, so the reader is dropped and every pending request
    /// fails, and the output is closed.
    pub fn give_up(&self) {
        self.inner.closing.cancel();
        self.inner.given_up.cancel();
    }

    /// [`Connection::close`], then waits until the output is written and shut,
    /// so a process may exit without losing its last lines.
    pub async fn close_and_flush(&self) {
        self.close();
        self.inner.flushed.cancelled().await;
    }

    /// Resolves once the peer's output ended and every pending request failed.
    /// Writing goes on until [`Connection::close`] or the last handle drops.
    pub async fn closed(&self) {
        self.inner.closed.cancelled().await;
    }

    /// Whether the peer went away. True already while the callbacks of
    /// [`Responder::on_cancel`] run for it, so one can tell a peer that left
    /// from one that cancelled.
    pub fn is_closed(&self) -> bool {
        matches!(*lock(&self.inner.outgoing), Outgoing::Closed(_))
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

enum Frame {
    Line,
    /// The line holds only its first `MAX_LINE_BYTES + 1` bytes. The rest was
    /// skipped.
    TooLong,
    End,
}

async fn read_lines(
    inner: Arc<Inner>,
    reader: impl AsyncRead + Unpin,
    handler: impl Handler,
    exit: impl Future<Output = String>,
) {
    let mut reader = BufReader::new(reader).take(0);
    let mut line = Vec::new();
    let mut unreadable = None;
    loop {
        let frame = tokio::select! {
            frame = next_frame(&mut reader, &mut line) => frame,
            () = inner.given_up.cancelled() => break,
        };
        match frame {
            Ok(Frame::Line) => dispatch(&inner, &handler, &line),
            Ok(Frame::TooLong) => {
                if !reject_oversized(&inner, &line) {
                    inner.closing.cancel();
                    unreadable = Some(format!("sent a {}", line_too_long()));
                    break;
                }
            }
            Ok(Frame::End) => break,
            Err(e) => {
                warn!(peer = %inner.name, error = %e, "could not read from peer");
                break;
            }
        }
    }
    // A peer that still writes would else wait for this side before it exits.
    drop(reader);
    handler.output_ended();
    let exit = exit.await;
    let reason = unreadable.unwrap_or(exit);
    let error = RpcError::internal(format!("{} {reason}", inner.name));
    debug!(peer = %inner.name, reason = %error.message, "peer gone");
    handler.closed(&error);
    inner.shut(&error);
    inner.closed.cancel();
}

async fn next_frame<R: AsyncRead + Unpin>(
    reader: &mut Take<BufReader<R>>,
    line: &mut Vec<u8>,
) -> io::Result<Frame> {
    line.clear();
    reader.set_limit(MAX_LINE_BYTES as u64 + 1);
    if reader.read_until(NEWLINE, line).await? == 0 {
        return Ok(Frame::End);
    }
    if line.last() == Some(&NEWLINE) {
        line.pop();
        return Ok(Frame::Line);
    }
    if line.len() <= MAX_LINE_BYTES {
        return Ok(Frame::Line);
    }
    skip_line(reader.get_mut()).await?;
    Ok(Frame::TooLong)
}

async fn skip_line(reader: &mut (impl AsyncBufRead + Unpin)) -> io::Result<()> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(());
        }
        let newline = available.iter().position(|&byte| byte == NEWLINE);
        let skipped = newline.map_or(available.len(), |at| at + 1);
        reader.consume(skipped);
        if newline.is_some() {
            return Ok(());
        }
    }
}

fn dispatch(inner: &Arc<Inner>, handler: &impl Handler, line: &[u8]) {
    if line.trim_ascii().is_empty() {
        return;
    }
    match serde_json::from_slice::<Value>(line) {
        Ok(Value::Object(message)) => dispatch_message(inner, handler, message),
        Ok(Value::Array(batch)) => {
            warn!(peer = %inner.name, len = batch.len(), "batch from peer");
            batch
                .into_iter()
                .filter(|item| item.get(METHOD).is_some())
                .filter_map(|mut item| item.get_mut(ID).map(Value::take))
                .for_each(|id| inner.reject(id, INVALID_REQUEST, NO_BATCHES));
        }
        Ok(_) => warn!(peer = %inner.name, "message from peer is not an object"),
        Err(e) => {
            warn!(peer = %inner.name, error = %e, "invalid JSON from peer");
            inner.reject(Value::Null, PARSE_ERROR, NOT_JSON);
        }
    }
}

fn dispatch_message(inner: &Arc<Inner>, handler: &impl Handler, mut message: Map<String, Value>) {
    let id = message.remove(ID);
    match (message.remove(METHOD), id) {
        (Some(Value::String(method)), id) => {
            let params = message.remove(PARAMS).unwrap_or_default();
            match id {
                Some(id) => inner.accept(handler, id, method, params),
                None if method == CANCEL_REQUEST => inner.cancel_inbound(params.get(REQUEST_ID)),
                None => handler.notification(Notification { method, params }),
            }
        }
        (Some(_), Some(id)) => inner.reject(id, INVALID_REQUEST, METHOD_NOT_STRING),
        (Some(_), None) => warn!(peer = %inner.name, "notification whose method is not a string"),
        (None, Some(id)) => inner.settle(&id, answer(message)),
        (None, None) => warn!(peer = %inner.name, "message with neither method nor id"),
    }
}

/// `"error": null` reads as no error, as some peers send it beside a result.
fn answer(mut message: Map<String, Value>) -> Result<Value, RpcError> {
    match message.remove(ERROR) {
        None | Some(Value::Null) => Ok(message.remove(RESULT).unwrap_or_default()),
        Some(error) => {
            Err(serde_json::from_value(error)
                .unwrap_or_else(|_| RpcError::internal(MALFORMED_ERROR)))
        }
    }
}

fn line_too_long() -> String {
    format!("{LINE_TOO_LONG} of {MAX_LINE_BYTES} bytes")
}

/// When the start of the line names the id, a request gets an error answer
/// and an answer fails its request. `false` for anything else: nobody would hear
/// of the gap, so the connection has to end.
fn reject_oversized(inner: &Inner, start: &[u8]) -> bool {
    let head = Head::read(start);
    warn!(peer = %inner.name, id = ?head.id, limit = MAX_LINE_BYTES, "line from peer too long");
    let error = RpcError::new(INVALID_REQUEST, line_too_long());
    match head {
        Head {
            id: Some(id),
            request: true,
            ..
        } => inner.write(&response(id, Err(error))),
        Head {
            id: Some(id),
            response: true,
            ..
        } => inner.settle(&id, Err(error)),
        _ => return false,
    }
    true
}

/// What the start of a line too long to parse says about it.
#[derive(Default)]
struct Head {
    id: Option<Value>,
    request: bool,
    response: bool,
}

impl Head {
    /// Reads keys only until the id and the kind are known, so the line may
    /// be cut off after them.
    fn read(start: &[u8]) -> Self {
        let mut head = Self::default();
        let _ = (&mut head).deserialize(&mut serde_json::Deserializer::from_slice(start));
        head
    }

    fn known(&self) -> bool {
        self.id.is_some() && (self.request || self.response)
    }
}

impl<'de> DeserializeSeed<'de> for &mut Head {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for &mut Head {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(EXPECTING_MESSAGE)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                ID => self.id = Some(map.next_value()?),
                METHOD => self.request = true,
                RESULT | ERROR => self.response = true,
                _ => {}
            }
            if self.known() {
                break;
            }
            if key != ID {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(())
    }
}

/// Lines queued before [`Connection::close`] are still written.
async fn write_lines(
    writer: impl AsyncWrite + Unpin,
    lines: UnboundedReceiver<String>,
    backlog: Arc<Backlog>,
    closing: CancellationToken,
    flushed: CancellationToken,
) {
    drain_lines(writer, lines, &backlog, closing).await;
    flushed.cancel();
}

async fn drain_lines(
    mut writer: impl AsyncWrite + Unpin,
    mut lines: UnboundedReceiver<String>,
    backlog: &Backlog,
    closing: CancellationToken,
) {
    loop {
        let line = tokio::select! {
            biased;
            line = lines.recv() => line,
            () = closing.cancelled() => None,
        };
        let Some(line) = line else {
            break;
        };
        if let Err(e) = write_line(&mut writer, &line).await {
            debug!(error = %e, "peer stopped reading");
            return;
        }
        backlog.bytes.fetch_sub(line.len(), Ordering::AcqRel);
        backlog.written.notify_waiters();
    }
    let _ = writer.shutdown().await;
}

async fn write_line(writer: &mut (impl AsyncWrite + Unpin), line: &str) -> io::Result<()> {
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await
}

/// Keys in the order JSON-RPC lists them, which peers that keep key order
/// show as written.
fn message(id: Option<Value>, method: &str, params: Value) -> Value {
    let mut message = Map::new();
    message.insert(JSONRPC.into(), JSONRPC_VERSION.into());
    if let Some(id) = id {
        message.insert(ID.into(), id);
    }
    message.insert(METHOD.into(), method.into());
    if !params.is_null() {
        message.insert(PARAMS.into(), params);
    }
    Value::Object(message)
}

/// Our ids are numbers, but some peers echo them back as strings.
fn outgoing_id(id: &Value) -> Option<i64> {
    id.as_i64().or_else(|| id.as_str()?.parse().ok())
}

fn response(id: Value, result: Result<Value, RpcError>) -> Value {
    match result {
        Ok(result) => json!({ JSONRPC: JSONRPC_VERSION, ID: id, RESULT: result }),
        Err(error) => json!({ JSONRPC: JSONRPC_VERSION, ID: id, ERROR: error }),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use test_case::test_case;
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
    use tokio::sync::oneshot;

    use super::{
        CLOSED_OUTPUT, Connection, Handler, ID, INVALID_PARAMS, INVALID_REQUEST, JSONRPC,
        JSONRPC_VERSION, LINE_TOO_LONG, MALFORMED_ERROR, MAX_LINE_BYTES, METHOD, METHOD_NOT_FOUND,
        Notification, PARAMS, PARSE_ERROR, REQUEST_CANCELLED, Request, RpcError,
    };
    use crate::testing::{PEER, RawPeer, cancel_request, connect, notification, request};

    const ECHO: &str = "test/echo";
    const UNKNOWN: &str = "test/unknown";
    const PROGRESS: &str = "test/progress";
    const BAD_PARAMS: &str = "params are not an object";
    const PEER_ID: i64 = 7;
    const PEER_STRING_ID: &str = "call-7";
    const FOLLOW_UP_ID: i64 = 8;
    const UNKNOWN_ID: i64 = 99;
    const NOTIFICATION_COUNT: i64 = 5;
    const PAD_MARK: &str = "@pad@";
    const PAD_BYTE: u8 = b'x';
    const NOT_A_REQUEST: &str = "the handler expected a request";
    const NOT_A_NOTIFICATION: &str = "the handler expected a notification";
    const STILL_WRITING: &str = "the output ends once every handle is gone";
    const NOT_SHUT: &str = "a flushed output is shut";

    enum Seen {
        Request(Request),
        Notification(Notification),
        Closed(RpcError),
    }

    struct Recorder(UnboundedSender<Seen>);

    impl Handler for Recorder {
        fn request(&self, request: Request) -> Option<Request> {
            if request.method == UNKNOWN {
                return Some(request);
            }
            let _ = self.0.send(Seen::Request(request));
            None
        }

        fn notification(&self, notification: Notification) {
            if notification.method != UNKNOWN {
                let _ = self.0.send(Seen::Notification(notification));
            }
        }

        fn closed(&self, error: &RpcError) {
            let _ = self.0.send(Seen::Closed(error.clone()));
        }
    }

    fn recorded() -> (Connection, RawPeer, UnboundedReceiver<Seen>) {
        let (seen_tx, seen_rx) = unbounded_channel();
        let (conn, peer) = connect(|_| Recorder(seen_tx));
        (conn, peer, seen_rx)
    }

    async fn next_request(seen: &mut UnboundedReceiver<Seen>) -> Request {
        let Some(Seen::Request(request)) = seen.recv().await else {
            panic!("{NOT_A_REQUEST}");
        };
        request
    }

    fn peer_gone() -> RpcError {
        RpcError::internal(format!("{PEER} {CLOSED_OUTPUT}"))
    }

    /// A line one byte over the limit, padded where `head` holds [`PAD_MARK`].
    fn oversized(head: &Value) -> Vec<u8> {
        let head = head.to_string();
        let (before, after) = head.split_once(PAD_MARK).unwrap();
        let mut line = Vec::with_capacity(MAX_LINE_BYTES + 1);
        line.extend_from_slice(before.as_bytes());
        line.resize(MAX_LINE_BYTES + 1 - after.len(), PAD_BYTE);
        line.extend_from_slice(after.as_bytes());
        line
    }

    /// The follow-up request is answered, so the connection still reads.
    async fn assert_follow_up_served(peer: &mut RawPeer, seen: &mut UnboundedReceiver<Seen>) {
        peer.send(&request(json!(FOLLOW_UP_ID), ECHO, json!({})))
            .await;
        next_request(seen).await.respond(Ok(json!({})));
        assert_eq!(
            peer.recv().await,
            json!({"jsonrpc": JSONRPC_VERSION, "id": FOLLOW_UP_ID, "result": {}})
        );
    }

    #[test_case(json!({"result": {"done": true}}), Ok(json!({"done": true})) ; "result")]
    #[test_case(json!({"error": {"code": INVALID_PARAMS, "message": BAD_PARAMS}}), Err(RpcError::new(INVALID_PARAMS, BAD_PARAMS)) ; "error")]
    #[test_case(json!({"error": null, "result": {"done": true}}), Ok(json!({"done": true})) ; "null_error_beside_a_result")]
    #[test_case(json!({"error": null}), Ok(Value::Null) ; "null_error_alone")]
    #[test_case(json!({"error": BAD_PARAMS}), Err(RpcError::internal(MALFORMED_ERROR)) ; "malformed_error")]
    #[tokio::test]
    async fn request_resolves_with_the_peer_answer(
        fields: Value,
        expected: Result<Value, RpcError>,
    ) {
        let (conn, mut peer, _seen) = recorded();
        let params = json!({"text": "hi"});
        let pending = conn.request(ECHO, params.clone());

        let sent = peer.recv().await;
        assert_eq!(sent, request(sent["id"].clone(), ECHO, params));
        let mut reply = fields;
        reply["jsonrpc"] = json!(JSONRPC_VERSION);
        reply["id"] = sent["id"].clone();
        peer.send(&reply).await;

        assert_eq!(pending.await, expected);
    }

    #[tokio::test]
    async fn request_keys_follow_json_rpc_order() {
        let (conn, mut peer, _seen) = recorded();
        let _pending = conn.request(ECHO, json!({}));

        let sent = peer.recv().await;
        let keys: Vec<&str> = sent
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, [JSONRPC, ID, METHOD, PARAMS]);
    }

    #[test_case(false ; "numeric_echo")]
    #[test_case(true ; "string_echo")]
    #[tokio::test]
    async fn an_echo_of_our_id_answers_its_request(as_string: bool) {
        let (conn, mut peer, _seen) = recorded();
        let pending = conn.request(ECHO, json!({}));

        let id = peer.recv().await["id"].clone();
        let id = if as_string { json!(id.to_string()) } else { id };
        peer.send(&json!({"jsonrpc": JSONRPC_VERSION, "id": id, "result": {}}))
            .await;

        assert_eq!(pending.await, Ok(json!({})));
    }

    #[tokio::test]
    async fn close_and_flush_returns_once_queued_lines_are_written() {
        let (conn, mut peer, _seen) = recorded();
        conn.notify(PROGRESS, json!({}));

        conn.close_and_flush().await;

        assert_eq!(peer.recv().await, notification(PROGRESS, json!({})));
        assert!(peer.ended().await, "{NOT_SHUT}");
    }

    #[test_case(json!(PEER_ID) ; "numeric_id")]
    #[test_case(json!(PEER_STRING_ID) ; "string_id")]
    #[tokio::test]
    async fn peer_request_is_answered_under_its_id(id: Value) {
        let (_conn, mut peer, mut seen) = recorded();
        let params = json!({"text": "hi"});
        peer.send(&request(id.clone(), ECHO, params.clone())).await;

        let incoming = next_request(&mut seen).await;
        assert_eq!(incoming.method, ECHO);
        assert_eq!(incoming.params, params);
        incoming.respond(Ok(params.clone()));

        assert_eq!(
            peer.recv().await,
            json!({"jsonrpc": JSONRPC_VERSION, "id": id, "result": params})
        );
    }

    #[tokio::test]
    async fn unknown_request_gets_method_not_found_and_unknown_notification_nothing() {
        let (_conn, mut peer, mut seen) = recorded();
        peer.send(&notification(UNKNOWN, json!({}))).await;
        peer.send(&request(json!(PEER_ID), UNKNOWN, json!({})))
            .await;

        let answer = peer.recv().await;
        assert_eq!(answer["id"], PEER_ID);
        assert_eq!(answer["error"]["code"], METHOD_NOT_FOUND);
        assert!(seen.try_recv().is_err());
    }

    #[test_case(b"{\"id\": 7, \"method\"", Some((Value::Null, PARSE_ERROR)) ; "invalid_json")]
    #[test_case(b"{\"id\": 7, \"method\": \"test/\xff\"}", Some((Value::Null, PARSE_ERROR)) ; "invalid_utf8")]
    #[test_case(b"[{\"id\": 7, \"method\": \"test/echo\"}, {\"method\": \"test/echo\"}]", Some((json!(PEER_ID), INVALID_REQUEST)) ; "batch")]
    #[test_case(b"{\"id\": 7, \"method\": 5}", Some((json!(PEER_ID), INVALID_REQUEST)) ; "method_not_a_string")]
    #[test_case(b"{\"method\": 5}", None ; "notification_method_not_a_string")]
    #[test_case(b"7", None ; "not_an_object")]
    #[tokio::test]
    async fn malformed_line_is_answered_and_reading_goes_on(
        line: &[u8],
        expected: Option<(Value, i32)>,
    ) {
        let (_conn, mut peer, mut seen) = recorded();
        peer.send_line(line).await;

        if let Some((id, code)) = expected {
            let answer = peer.recv().await;
            assert_eq!(answer["id"], id);
            assert_eq!(answer["error"]["code"], code);
        }
        assert_follow_up_served(&mut peer, &mut seen).await;
    }

    #[tokio::test]
    async fn an_oversized_request_is_answered_and_reading_goes_on() {
        let (_conn, mut peer, mut seen) = recorded();
        let head = request(json!(PEER_ID), ECHO, json!({ "text": PAD_MARK }));
        peer.send_line(&oversized(&head)).await;

        let answer = peer.recv().await;
        assert_eq!(answer["id"], PEER_ID);
        assert_eq!(answer["error"]["code"], INVALID_REQUEST);
        assert_follow_up_served(&mut peer, &mut seen).await;
    }

    /// Nobody waits for an answer to it, so only the end of the connection tells of the
    /// gap.
    #[tokio::test]
    async fn an_oversized_notification_ends_the_connection() {
        let (conn, mut peer, mut seen) = recorded();
        let pending = conn.request(ECHO, Value::Null);
        peer.recv().await;
        let head = notification(ECHO, json!({ "text": PAD_MARK }));
        peer.send_line(&oversized(&head)).await;

        let error = pending.await.unwrap_err();
        assert!(error.message.contains(LINE_TOO_LONG), "{error}");
        assert!(matches!(seen.recv().await, Some(Seen::Closed(told)) if told == error));
        assert!(peer.ended().await, "{NOT_SHUT}");
    }

    #[tokio::test]
    async fn oversized_answer_fails_its_request() {
        let (conn, mut peer, _seen) = recorded();
        let pending = conn.request(ECHO, Value::Null);
        let sent = peer.recv().await;

        let head =
            json!({"id": sent["id"], "jsonrpc": JSONRPC_VERSION, "result": {"text": PAD_MARK}});
        peer.send_line(&oversized(&head)).await;

        assert_eq!(pending.await.unwrap_err().code, INVALID_REQUEST);
    }

    #[tokio::test]
    async fn notifications_sent_before_an_answer_are_handled_first() {
        let (conn, mut peer, mut seen) = recorded();
        let pending = conn.request(ECHO, Value::Null);
        let sent = peer.recv().await;
        for n in 0..NOTIFICATION_COUNT {
            peer.send(&notification(PROGRESS, json!({ "n": n }))).await;
        }
        peer.answer(&sent, json!({})).await;

        pending.await.unwrap();
        for n in 0..NOTIFICATION_COUNT {
            let Ok(Seen::Notification(handled)) = seen.try_recv() else {
                panic!("{NOT_A_NOTIFICATION}");
            };
            assert_eq!(handled.params, json!({ "n": n }));
        }
    }

    #[tokio::test]
    async fn peer_cancel_reaches_the_handler_and_answers_cancelled() {
        let (_conn, mut peer, mut seen) = recorded();
        peer.send(&request(json!(PEER_ID), ECHO, json!({}))).await;
        let incoming = next_request(&mut seen).await;
        let (cancelled_tx, cancelled_rx) = oneshot::channel();
        incoming.responder.on_cancel(move || {
            let _ = cancelled_tx.send(());
        });

        peer.send(&cancel_request(json!(UNKNOWN_ID))).await;
        peer.send(&cancel_request(json!(PEER_ID))).await;
        cancelled_rx.await.unwrap();
        drop(incoming);

        let answer = peer.recv().await;
        assert_eq!(answer["id"], PEER_ID);
        assert_eq!(answer["error"]["code"], REQUEST_CANCELLED);
    }

    #[tokio::test]
    async fn only_an_unanswered_request_is_cancelled_when_dropped() {
        let (conn, mut peer, _seen) = recorded();
        let pending = conn.request(ECHO, Value::Null);
        let sent = peer.recv().await;

        drop(pending);
        assert_eq!(peer.recv().await, cancel_request(sent["id"].clone()));

        peer.answer(&sent, json!({"late": true})).await;
        let next = conn.request(ECHO, Value::Null);
        let sent_next = peer.recv().await;
        assert_ne!(sent_next["id"], sent["id"]);
        peer.answer(&sent_next, json!({})).await;
        assert_eq!(next.await, Ok(json!({})));

        conn.notify(PROGRESS, json!({}));
        assert_eq!(peer.recv().await, notification(PROGRESS, json!({})));
    }

    #[tokio::test]
    async fn peer_gone_fails_every_pending_request() {
        let (conn, mut peer, mut seen) = recorded();
        let first = conn.request(ECHO, Value::Null);
        let second = conn.request(ECHO, Value::Null);
        peer.recv().await;
        peer.recv().await;

        drop(peer);

        let gone = peer_gone();
        assert_eq!(first.await, Err(gone.clone()));
        assert_eq!(second.await, Err(gone.clone()));
        assert!(matches!(seen.recv().await, Some(Seen::Closed(error)) if error == gone));
        conn.closed().await;
        assert_eq!(conn.request(ECHO, Value::Null).await, Err(gone));
    }

    #[tokio::test]
    async fn output_outlives_the_end_of_input() {
        let (conn, mut peer, mut seen) = recorded();
        peer.send(&request(json!(PEER_ID), ECHO, json!({}))).await;
        let incoming = next_request(&mut seen).await;
        let pending = conn.request(ECHO, Value::Null);
        peer.recv().await;

        peer.close_output().await;
        assert_eq!(pending.await, Err(peer_gone()));
        conn.closed().await;

        let late = json!({"late": true});
        incoming.respond(Ok(late.clone()));
        conn.notify(PROGRESS, json!({}));
        assert_eq!(
            peer.recv().await,
            json!({"jsonrpc": JSONRPC_VERSION, "id": PEER_ID, "result": late})
        );
        assert_eq!(peer.recv().await, notification(PROGRESS, json!({})));

        drop(conn);
        assert!(peer.ended().await, "{STILL_WRITING}");
    }
}
