//! Epoch milliseconds by the host's clock, which every time on the log is in.

use std::future::pending;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::time::{self, sleep_until};

pub fn now_ms() -> u64 {
    since_epoch(SystemTime::now())
}

pub fn epoch_ms(at: Instant) -> u64 {
    let now = SystemTime::now();
    since_epoch(now.checked_sub(at.elapsed()).unwrap_or(now))
}

/// Resolves at `deadline`, never without one.
pub(crate) async fn until(deadline: Option<time::Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => pending().await,
    }
}

fn since_epoch(at: SystemTime) -> u64 {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO);
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}
