//! Its own binary, because it swaps the global allocator to stop a send halfway.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::future::poll_fn;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::task::Poll;
use std::thread;
use std::time::Duration;

use maki_agent::channel::try_recv;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::unbounded_channel;

const HANG_GUARD: Duration = Duration::from_secs(20);
const NEVER_STALLED: &str = "no send allocated, so none stopped halfway";
const THREAD_STUCK: &str = "the read parked the thread and took the wake of its block_on";
/// Past tokio's coop budget of 128 a constrained read finds nothing.
const PAST_COOP_BUDGET: usize = 1000;

#[global_allocator]
static ALLOC: StallingAllocator = StallingAllocator;

thread_local! {
    static STALL: Cell<Option<Stall>> = const { Cell::new(None) };
}

/// Holds up the next allocation of the thread it is set on.
struct Stall {
    reached: Sender<()>,
    release: Receiver<()>,
}

struct StallingAllocator;

unsafe impl GlobalAlloc for StallingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if let Some(stall) = STALL.try_with(Cell::take).ok().flatten() {
            let _ = stall.reached.send(());
            let _ = stall.release.recv();
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

/// A send claims its slot first and then allocates the block the slot is in,
/// so a stalled allocation leaves a message that is counted but not there.
#[test]
fn a_half_done_send_reads_as_empty_and_costs_no_wake() {
    let (tx, mut rx) = unbounded_channel();
    let (reached, stalled) = channel();
    let (release, released) = channel();
    let sender = thread::spawn(move || {
        STALL.set(Some(Stall {
            reached,
            release: released,
        }));
        let mut sent = 0;
        while let Some(stall) = STALL.take() {
            STALL.set(Some(stall));
            tx.send(sent).unwrap();
            sent += 1;
        }
        sent
    });
    stalled.recv_timeout(HANG_GUARD).expect(NEVER_STALLED);

    let (report, reported) = channel();
    thread::spawn(move || {
        let mut read = None;
        let read = Runtime::new().unwrap().block_on(poll_fn(|cx| {
            if let Some(read) = read.take() {
                return Poll::Ready(read);
            }
            cx.waker().wake_by_ref();
            let mut values = Vec::new();
            let end = loop {
                match try_recv(&mut rx) {
                    Ok(value) => values.push(value),
                    Err(end) => break end,
                }
            };
            read = Some((values, end));
            Poll::Pending
        }));
        report.send((read, rx)).unwrap();
    });
    let ((values, end), mut rx) = reported.recv_timeout(HANG_GUARD).expect(THREAD_STUCK);
    release.send(()).unwrap();
    let sent = sender.join().unwrap();

    assert_eq!(end, TryRecvError::Empty);
    assert_eq!(values, (0..sent - 1).collect::<Vec<_>>());
    assert_eq!(try_recv(&mut rx), Ok(sent - 1));
    assert_eq!(try_recv(&mut rx), Err(TryRecvError::Disconnected));
}

#[tokio::test]
async fn a_backlog_is_read_past_the_coop_budget() {
    let (tx, mut rx) = unbounded_channel();
    for value in 0..PAST_COOP_BUDGET {
        tx.send(value).unwrap();
    }
    for value in 0..PAST_COOP_BUDGET {
        assert_eq!(try_recv(&mut rx), Ok(value));
    }
    assert_eq!(try_recv(&mut rx), Err(TryRecvError::Empty));
}
