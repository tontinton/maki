//! Feeds monty's memory counters so `max_memory` holds in-process.
//!
//! monty checks `LIVE_MEMORY - BASELINE_MEMORY` at VM checkpoints,
//! but something must feed those counters. Upstream feeds them with
//! `monty-alloc` in a throwaway worker process that dies on a breach. maki
//! runs the interpreter in-process, so this allocator does the accounting
//! instead: it charges allocations made by a thread holding a
//! [`SandboxScope`], and monty's tracker turns a breach into a plain
//! Python `MemoryError`.
//!
//! Being the `#[global_allocator]` of every binary that links this crate
//! (a second one anywhere fails to compile), enforcement can never go
//! silently missing. Outside a scope each allocation pays one thread-local
//! read and touches nothing shared.
//!
//! The counters are process-wide, so overlapping runs share one budget:
//! only the outermost rebases the baseline, and the tightest `max_memory`
//! wins. Serializing instead would deadlock, because a script suspended in
//! a `task` call holds its scope while the subagent it waits on starts a
//! run of its own.
//!
//! The accounting is approximate: only the text of a tool result or a file
//! read is counted when it comes in from another thread, and whatever else the
//! host hands over is refunded when the sandbox frees it without ever having
//! been charged. Good enough as a guardrail against runaway agent code, not a
//! security boundary. Once
//! monty ships `set_memory_probe` (pydantic/monty#740) the counter becomes
//! thread-local and the sharing and rebasing go away.
//!
//! A session keeps its globals between runs, so each scope also counts what
//! its own thread leaves allocated. The next run of that session starts with
//! those bytes already on its bill. Host work on that thread stays out of
//! the count, and memory that changes hands is moved by hand, see [`host`],
//! [`adopt`] and [`release`].

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::Relaxed;

use monty_types::{BASELINE_MEMORY, LIVE_MEMORY};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

thread_local! {
    static THREAD: Cell<Thread> = const { Cell::new(Thread::Outside) };
}

/// The bytes are what the thread's session has left allocated. Signed,
/// because the thread also frees blocks it was never charged for.
#[derive(Clone, Copy)]
enum Thread {
    Outside,
    Sandbox(isize),
    /// In a [`SandboxScope`], but running host code, see [`host`].
    Host(isize),
}

struct CountingAllocator;

fn signed(size: usize) -> isize {
    isize::try_from(size).unwrap_or(isize::MAX)
}

/// Whether the allocator should count this block, which it does only for
/// the sandbox's own code.
fn track(delta: isize) -> bool {
    THREAD
        .try_with(|thread| match thread.get() {
            Thread::Sandbox(kept) => {
                thread.set(Thread::Sandbox(kept.saturating_add(delta)));
                true
            }
            Thread::Outside | Thread::Host(_) => false,
        })
        .unwrap_or(false)
}

fn charge(size: usize) {
    if track(signed(size)) {
        LIVE_MEMORY.fetch_add(size, Relaxed);
    }
}

/// Saturating: the sandbox thread frees blocks it was never charged for
/// (allocated outside the scope), and wrapping below zero would read as a
/// huge live count and trip the limit instantly.
fn refund(size: usize) {
    if track(-signed(size)) {
        sub_live(size);
    }
}

fn sub_live(size: usize) {
    let _ = LIVE_MEMORY.try_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(size)));
}

/// Runs host work on the sandbox thread without billing the sandbox for it.
/// What the host builds there (output lines, tool arguments) is freed by
/// other threads, where no refund would ever reach the count.
pub(crate) fn host<T>(work: impl FnOnce() -> T) -> T {
    if let Thread::Sandbox(kept) = THREAD.get() {
        THREAD.set(Thread::Host(kept));
    }
    let done = work();
    if let Thread::Host(kept) = THREAD.get() {
        THREAD.set(Thread::Sandbox(kept));
    }
    done
}

/// Memory changing hands, which no allocation shows: a block the host built
/// and the sandbox now owns (`delta > 0`, a tool result), or one the sandbox
/// built and the host takes away (`delta < 0`, a file write).
fn transfer(delta: isize) -> bool {
    match THREAD.get() {
        Thread::Outside => false,
        Thread::Sandbox(kept) => {
            THREAD.set(Thread::Sandbox(kept.saturating_add(delta)));
            true
        }
        Thread::Host(kept) => {
            THREAD.set(Thread::Host(kept.saturating_add(delta)));
            true
        }
    }
}

pub(crate) fn adopt(size: usize) {
    if transfer(signed(size)) {
        LIVE_MEMORY.fetch_add(size, Relaxed);
    }
}

pub(crate) fn release(size: usize) {
    if transfer(-signed(size)) {
        sub_live(size);
    }
}

// SAFETY: every method forwards to `System` unchanged; the accounting on
// the side touches no pointers.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        charge(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        charge(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        refund(layout.size());
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if let Some(grown) = new_size.checked_sub(layout.size()) {
            charge(grown);
        } else {
            refund(layout.size() - new_size);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

static ACTIVE_SCOPES: AtomicUsize = AtomicUsize::new(0);

/// Whether another run is on the bill right now, so a breach of the limit
/// may be its doing.
pub(crate) fn budget_is_shared() -> bool {
    ACTIVE_SCOPES.load(Relaxed) > 1
}

fn shift_baseline(shift: impl Fn(usize) -> usize) {
    let _ = BASELINE_MEMORY.try_update(Relaxed, Relaxed, |baseline| Some(shift(baseline)));
}

/// Marks the current thread as the interpreter's for the scope's lifetime.
/// The first live scope rebases the counters so the bill starts from zero;
/// later ones join its budget rather than forgiving it their usage.
///
/// A session's `kept` bytes are on the bill only while it runs: the scope
/// puts them there on the way in, and takes what the session holds by then
/// off again on the way out. Otherwise a script waiting on a subagent would
/// go on paying for the globals that subagent kept.
pub(crate) struct SandboxScope;

impl SandboxScope {
    pub(crate) fn enter(kept: usize) -> Self {
        if ACTIVE_SCOPES.fetch_add(1, Relaxed) == 0 {
            BASELINE_MEMORY.store(LIVE_MEMORY.load(Relaxed), Relaxed);
        }
        shift_baseline(|baseline| baseline.saturating_sub(kept));
        THREAD.set(Thread::Sandbox(signed(kept)));
        SandboxScope
    }

    pub(crate) fn kept(&self) -> usize {
        match THREAD.get() {
            Thread::Sandbox(kept) | Thread::Host(kept) => usize::try_from(kept).unwrap_or(0),
            Thread::Outside => 0,
        }
    }
}

impl Drop for SandboxScope {
    fn drop(&mut self) {
        let kept = self.kept();
        shift_baseline(|baseline| baseline.saturating_add(kept));
        THREAD.set(Thread::Outside);
        ACTIVE_SCOPES.fetch_sub(1, Relaxed);
    }
}
