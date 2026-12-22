use futures::FutureExt;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::task::coop::unconstrained;

/// `rx.try_recv()` for a thread that sits in a `block_on`, like the Lua and
/// the UI thread. When a send is half done, tokio's own parks the thread until
/// it lands, and that park takes the wake the `block_on` is owed. The thread
/// then sleeps on while its tasks are ready.
///
/// Here such a message reads as [`TryRecvError::Empty`]. This also drops the
/// waker an earlier poll of `rx` left, so before it waits the caller must poll
/// `rx` again, or have the sender wake it some other way after the send.
///
/// Unconstrained, since once the task spent tokio's coop budget a full channel
/// reads as empty.
pub fn try_recv<T>(rx: &mut UnboundedReceiver<T>) -> Result<T, TryRecvError> {
    match unconstrained(rx.recv()).now_or_never() {
        Some(Some(value)) => Ok(value),
        Some(None) => Err(TryRecvError::Disconnected),
        None => Err(TryRecvError::Empty),
    }
}
