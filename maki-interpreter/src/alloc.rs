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
//! The accounting is approximate: tool results are allocated on other
//! threads (never charged) yet often freed inside the scope (refunded), so
//! a large result grants that much unearned headroom. Good enough as a
//! guardrail against runaway agent code, not a security boundary. Once
//! monty ships `set_memory_probe` (pydantic/monty#740) the counter becomes
//! thread-local and the sharing and rebasing go away.
//!
//! A session keeps its globals between runs, so each scope also counts what
//! its own thread leaves allocated. The next run of that session starts with
//! those bytes already on its bill.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::Relaxed;

use monty_types::{BASELINE_MEMORY, LIVE_MEMORY};

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator;

thread_local! {
    /// `Some` while the thread holds a [`SandboxScope`]: the bytes its session
    /// has left allocated. Signed, because the thread also frees blocks it was
    /// never charged for.
    static KEPT: Cell<Option<isize>> = const { Cell::new(None) };
}

struct CountingAllocator;

fn signed(size: usize) -> isize {
    isize::try_from(size).unwrap_or(isize::MAX)
}

/// Whether the thread is in a scope, which is also when the bytes count.
fn track(delta: isize) -> bool {
    KEPT.try_with(|kept| {
        kept.get()
            .map(|bytes| kept.set(Some(bytes.saturating_add(delta))))
            .is_some()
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
        let _ = LIVE_MEMORY.try_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(size)));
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

/// Marks the current thread as the interpreter's for the scope's lifetime.
/// The first live scope rebases the counters so the run starts from the
/// `kept` bytes of its session; later ones join its budget rather than
/// forgiving it their usage.
pub(crate) struct SandboxScope;

impl SandboxScope {
    pub(crate) fn enter(kept: usize) -> Self {
        if ACTIVE_SCOPES.fetch_add(1, Relaxed) == 0 {
            let live = LIVE_MEMORY.load(Relaxed);
            BASELINE_MEMORY.store(live.saturating_sub(kept), Relaxed);
        }
        KEPT.set(Some(signed(kept)));
        SandboxScope
    }

    pub(crate) fn kept(&self) -> usize {
        KEPT.get()
            .and_then(|bytes| usize::try_from(bytes).ok())
            .unwrap_or(0)
    }
}

impl Drop for SandboxScope {
    fn drop(&mut self) {
        KEPT.set(None);
        ACTIVE_SCOPES.fetch_sub(1, Relaxed);
    }
}
