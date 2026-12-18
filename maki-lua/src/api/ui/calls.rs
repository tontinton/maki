//! Questions the host asked a client and still waits on, keyed by
//! [`UiCallId`]. The client answers by id, so no reply channel crosses the
//! wire. A caller holds a [`PendingCall`]. Dropping it removes the entry and
//! tells the client, and a late answer then finds nothing and is dropped.
//! Each entry remembers the client it asked, and only that client's answer
//! counts.

use std::any::Any;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

use maki_protocol::{SubscriptionId, UiCallId, UiRequest};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

use super::wire::{Routed, UiTarget};
use crate::api::util::command::{UI_DROPPED_ERR, UiAction};

pub(crate) const BAD_REPLY_ERR: &str = "ui client answered in an unexpected shape";

enum Answer {
    Local(Box<dyn Any + Send>),
    Wire(Value),
    Dropped,
}

type Resolve = Box<dyn FnOnce(Answer) + Send>;

struct Pending {
    asked: UiTarget,
    resolve: Resolve,
}

/// Ids are unique for the life of the process, so one table serves every
/// plugin host in it.
static PENDING: LazyLock<Mutex<HashMap<UiCallId, Pending>>> = LazyLock::new(Mutex::default);
static NEXT_CALL: AtomicU64 = AtomicU64::new(1);

/// Never held across a Lua call or an await, so a drop inside a Lua GC
/// sweep can take it safely.
fn pending() -> MutexGuard<'static, HashMap<UiCallId, Pending>> {
    PENDING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn take(call: UiCallId) -> Option<Pending> {
    pending().remove(&call)
}

/// Takes {call} for a client's word on it, unless {call} was asked of
/// another client.
fn take_from(call: UiCallId, from: Option<&SubscriptionId>) -> Option<Resolve> {
    let mut pending = pending();
    let asked = &pending.get(&call)?.asked;
    if !asked.heard_from(from) {
        tracing::warn!(
            call = call.0,
            from = ?from,
            asked = ?asked,
            "ui reply ignored: the call was asked of another client"
        );
        return None;
    }
    pending.remove(&call).map(|entry| entry.resolve)
}

fn decode<T: DeserializeOwned>(value: Value) -> Option<T> {
    serde_json::from_value(value).ok()
}

/// Opens a call to {asked} whose answer may come back as JSON, from a
/// remote client.
pub(crate) fn open<T: DeserializeOwned + Send + 'static>(
    asked: UiTarget,
    cancel: Option<UnboundedSender<UiAction>>,
) -> (CallReply<T>, PendingCall<T>) {
    open_with(Some(decode::<T>), asked, cancel)
}

/// Opens a call only the in-process client can answer, for a reply too big
/// to copy.
pub(crate) fn open_local<T: Send + 'static>(
    asked: UiTarget,
    cancel: Option<UnboundedSender<UiAction>>,
) -> (CallReply<T>, PendingCall<T>) {
    open_with(None, asked, cancel)
}

fn open_with<T: Send + 'static>(
    wire: Option<fn(Value) -> Option<T>>,
    asked: UiTarget,
    cancel: Option<UnboundedSender<UiAction>>,
) -> (CallReply<T>, PendingCall<T>) {
    let call = UiCallId(NEXT_CALL.fetch_add(1, Ordering::Relaxed));
    let (tx, rx) = oneshot::channel();
    let resolve: Resolve = Box::new(move |answer| {
        let result = match answer {
            Answer::Local(value) => value.downcast::<T>().map(|v| *v).map_err(|_| BAD_REPLY_ERR),
            Answer::Wire(value) => wire.and_then(|decode| decode(value)).ok_or(BAD_REPLY_ERR),
            Answer::Dropped => Err(UI_DROPPED_ERR),
        };
        let _ = tx.send(result);
    });
    pending().insert(call, Pending { asked, resolve });
    let reply = CallReply {
        call,
        _value: PhantomData,
    };
    (reply, PendingCall { call, rx, cancel })
}

/// A `UiEvent::Reply` from {from}. False when nobody waits on {call} any
/// more, or it was asked of another client.
pub(crate) fn answer(call: UiCallId, from: Option<&SubscriptionId>, value: Value) -> bool {
    take_from(call, from)
        .map(|resolve| resolve(Answer::Wire(value)))
        .is_some()
}

/// A `UiEvent::Dropped` from {from}: the caller fails now.
pub(crate) fn refuse(call: UiCallId, from: Option<&SubscriptionId>) -> bool {
    take_from(call, from)
        .map(|resolve| resolve(Answer::Dropped))
        .is_some()
}

/// The client's half of a call, carried in the request. Dropping it unsent
/// refuses the call, so a request the client throws away never leaves its
/// caller waiting.
pub struct CallReply<T> {
    call: UiCallId,
    _value: PhantomData<fn(T)>,
}

impl<T: Send + 'static> CallReply<T> {
    pub fn call(&self) -> UiCallId {
        self.call
    }

    /// Hands {value} back when the caller stopped waiting.
    pub fn send(self, value: T) -> Result<(), T> {
        let Some(entry) = take(self.call) else {
            return Err(value);
        };
        (entry.resolve)(Answer::Local(Box::new(value)));
        Ok(())
    }

    pub fn is_closed(&self) -> bool {
        !pending().contains_key(&self.call)
    }
}

/// Refuses the call, unless `send` already took its entry.
impl<T> Drop for CallReply<T> {
    fn drop(&mut self) {
        if let Some(entry) = take(self.call) {
            (entry.resolve)(Answer::Dropped);
        }
    }
}

/// The caller's half of a call. Lua can own it (a coroutine parked on it)
/// and drop it inside a GC sweep, so its drop touches no Lua. It only takes
/// the table lock and sends the cancel to the client it asked.
pub(crate) struct PendingCall<T> {
    call: UiCallId,
    rx: oneshot::Receiver<Result<T, &'static str>>,
    cancel: Option<UnboundedSender<UiAction>>,
}

impl<T> Future for PendingCall<T> {
    type Output = Result<T, &'static str>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.rx)
            .poll(cx)
            .map(|answer| answer.unwrap_or(Err(UI_DROPPED_ERR)))
    }
}

impl<T> Drop for PendingCall<T> {
    fn drop(&mut self) {
        if let Some(entry) = take(self.call)
            && let Some(cancel) = &self.cancel
        {
            let routed = Routed {
                to: entry.asked,
                request: UiRequest::Cancel { call: self.call },
            };
            let _ = cancel.send(UiAction::Ui(Box::new(routed)));
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt;
    use serde_json::json;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;

    const ANSWER: i32 = 7;
    const ASKED: &str = "s-asked";
    const OTHER: &str = "s-other";

    #[derive(Clone, Copy, Debug)]
    enum Answerer {
        Local,
        Wire,
    }

    #[test_case(Answerer::Local ; "in_process_client")]
    #[test_case(Answerer::Wire ; "remote_client")]
    fn an_answer_by_id_reaches_its_caller(answerer: Answerer) {
        let (reply, pending) = open::<i32>(UiTarget::Every, None);
        match answerer {
            Answerer::Local => assert!(reply.send(ANSWER).is_ok()),
            Answerer::Wire => assert!(answer(reply.call(), None, json!(ANSWER))),
        }
        assert_eq!(pending.now_or_never(), Some(Ok(ANSWER)));
    }

    #[test]
    fn a_reply_the_client_drops_fails_the_caller() {
        let (reply, pending) = open::<i32>(UiTarget::Every, None);
        drop(reply);
        assert_eq!(pending.now_or_never(), Some(Err(UI_DROPPED_ERR)));
    }

    #[derive(Clone, Copy, Debug)]
    enum Call {
        Wire,
        LocalOnly,
    }

    #[test_case(Call::Wire, json!("seven") ; "wrong_shape")]
    #[test_case(Call::LocalOnly, json!(ANSWER) ; "local_only_call")]
    fn an_answer_the_caller_cannot_read_fails_it(call: Call, value: Value) {
        let (reply, pending) = match call {
            Call::Wire => open::<i32>(UiTarget::Every, None),
            Call::LocalOnly => open_local::<i32>(UiTarget::Every, None),
        };
        assert!(answer(reply.call(), None, value));
        assert_eq!(pending.now_or_never(), Some(Err(BAD_REPLY_ERR)));
    }

    #[test]
    fn a_caller_that_stops_waiting_cancels_the_call_with_the_client_asked() {
        let (cancel_tx, mut cancel_rx) = unbounded_channel();
        let asked = UiTarget::Client(client(ASKED));
        let (reply, pending) = open::<i32>(asked.clone(), Some(cancel_tx));
        let call = reply.call();

        drop(pending);

        assert!(reply.is_closed());
        assert_eq!(reply.send(ANSWER), Err(ANSWER), "a late answer is dropped");
        assert!(!answer(call, Some(&client(ASKED)), json!(ANSWER)));
        let Ok(UiAction::Ui(routed)) = cancel_rx.try_recv() else {
            panic!("the client must hear the cancel");
        };
        assert_eq!(
            *routed,
            Routed {
                to: asked,
                request: UiRequest::Cancel { call },
            }
        );
    }

    #[test]
    fn an_answered_call_sends_no_cancel() {
        let (cancel_tx, mut cancel_rx) = unbounded_channel();
        let (reply, pending) = open::<i32>(UiTarget::Every, Some(cancel_tx));
        reply.send(ANSWER).unwrap();
        drop(pending);
        assert!(cancel_rx.try_recv().is_err());
    }

    fn client(id: &str) -> SubscriptionId {
        SubscriptionId(id.into())
    }

    #[derive(Clone, Copy, Debug)]
    enum Word {
        Reply,
        Refusal,
    }

    #[test_case(Word::Reply ; "reply")]
    #[test_case(Word::Refusal ; "refusal")]
    fn another_clients_word_never_reaches_the_caller(word: Word) {
        let (reply, mut pending) = open::<i32>(UiTarget::Client(client(ASKED)), None);
        let (asked, other) = (client(ASKED), client(OTHER));
        let speak = |from: Option<&SubscriptionId>| match word {
            Word::Reply => answer(reply.call(), from, json!(ANSWER)),
            Word::Refusal => refuse(reply.call(), from),
        };

        assert!(!speak(Some(&other)), "another client cannot answer");
        assert!(!speak(None), "nor can a client with no id");
        assert!(
            (&mut pending).now_or_never().is_none(),
            "the caller still waits"
        );
        assert!(speak(Some(&asked)));
        assert!(pending.now_or_never().is_some());
    }
}
