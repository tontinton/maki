//! The signals that end maki. By default one kills it on the spot: the
//! processes its tools started keep running as orphans, no result is printed,
//! and the answer so far is lost. Here the first signal stops the session
//! instead, which stops that work, and maki exits as the signal would have once
//! it is torn down. In case the stop wedges, a second signal exits at once, and
//! a TUI does by itself. A signal the parent started maki with ignored stays
//! ignored, as with `maki -p ... &` in a script.

use std::io::{self, Write as _};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures::future::select_all;
use maki_agent::{CancelToken, CancelTrigger};
#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};
#[cfg(not(unix))]
use tokio::signal::windows::{CtrlC, ctrl_c};
use tokio::time::sleep;
use tracing::{info, warn};

#[cfg(unix)]
const WATCHED: [SignalKind; 2] = [SignalKind::interrupt(), SignalKind::terminate()];
/// A closed terminal hangs up on the TUI, often twice: its shell and the kernel both do.
#[cfg(unix)]
const WATCHED_BY_TUI: [SignalKind; 3] = [
    SignalKind::interrupt(),
    SignalKind::terminate(),
    SignalKind::hangup(),
];
/// Windows has no signal numbers; a Ctrl-C exits as SIGINT does elsewhere.
#[cfg(not(unix))]
const CTRL_C_NUMBER: i32 = 2;
/// A shell reports a process a signal killed as 128 plus the signal number.
const SIGNAL_EXIT_BASE: i32 = 128;
/// A TUI that is well is gone in a few seconds, as each step of its end has a limit. One that
/// hangs would stay for good with no terminal to see it on.
const TUI_END_LIMIT: Duration = Duration::from_secs(30);
const FORCED_EXIT: &str = "maki: signalled again, exiting without stopping background work";

#[cfg(unix)]
type SignalStream = Signal;
#[cfg(not(unix))]
type SignalStream = CtrlC;

pub struct Interrupt {
    stop: CancelToken,
    /// The number of the signal caught first.
    caught: Arc<OnceLock<i32>>,
}

impl Interrupt {
    pub fn install() -> Self {
        #[cfg(unix)]
        let signals = watched(&WATCHED);
        #[cfg(not(unix))]
        let signals = watched();
        Self::watching(signals, true)
    }

    /// For a TUI. A second signal does not force it, since a terminal that closes sends two
    /// and the first needs the time to save. [`TUI_END_LIMIT`] does.
    pub fn for_tui() -> Self {
        #[cfg(unix)]
        let signals = watched(&WATCHED_BY_TUI);
        #[cfg(not(unix))]
        let signals = watched();
        Self::watching(signals, false)
    }

    fn watching(signals: Vec<(i32, SignalStream)>, forces: bool) -> Self {
        let (trigger, stop) = CancelToken::new();
        let caught = Arc::new(OnceLock::new());
        if !signals.is_empty() {
            tokio::spawn(watch(signals, trigger, Arc::clone(&caught), forces));
        }
        Self { stop, caught }
    }

    /// Fires on the first signal.
    pub fn stop(&self) -> CancelToken {
        self.stop.clone()
    }

    /// Call once everything is torn down: exits as the caught signal would
    /// have, and returns when none was caught.
    pub async fn exit_if_caught(&self) {
        if let Some(&signal) = self.caught.get() {
            crate::exit(exit_code(signal)).await;
        }
    }
}

/// The signal streams to watch, each with its number for the exit code.
#[cfg(unix)]
fn watched(kinds: &[SignalKind]) -> Vec<(i32, SignalStream)> {
    kinds
        .iter()
        .copied()
        .filter(|&kind| !inherited_ignore(kind))
        .filter_map(|kind| match signal(kind) {
            Ok(stream) => Some((kind.as_raw_value(), stream)),
            Err(error) => {
                warn!(%error, signal = kind.as_raw_value(), "cannot catch the signal, it kills maki at once");
                None
            }
        })
        .collect()
}

#[cfg(not(unix))]
fn watched() -> Vec<(i32, SignalStream)> {
    match ctrl_c() {
        Ok(stream) => vec![(CTRL_C_NUMBER, stream)],
        Err(error) => {
            warn!(%error, "cannot catch Ctrl-C, it kills maki at once");
            Vec::new()
        }
    }
}

async fn watch(
    mut signals: Vec<(i32, SignalStream)>,
    trigger: CancelTrigger,
    caught: Arc<OnceLock<i32>>,
    forces: bool,
) {
    let Some(first) = next_signal(&mut signals).await else {
        return;
    };
    info!(signal = first, "signal caught, stopping the session");
    let _ = caught.set(first);
    trigger.cancel();
    if !forces {
        sleep(TUI_END_LIMIT).await;
        warn!(limit = ?TUI_END_LIMIT, "the end hangs, exiting without it");
        crate::exit_at_once(exit_code(first));
    }
    if let Some(second) = next_signal(&mut signals).await {
        let _ = writeln!(io::stderr(), "{FORCED_EXIT}");
        crate::exit_at_once(exit_code(second));
    }
}

/// `None` once a stream closes, which ends the watch.
async fn next_signal(signals: &mut [(i32, SignalStream)]) -> Option<i32> {
    let waits = signals
        .iter_mut()
        .map(|(number, stream)| Box::pin(async move { stream.recv().await.map(|()| *number) }));
    let (caught, _, _) = select_all(waits).await;
    caught
}

/// Non-interactive shells start background jobs with SIGINT ignored, and
/// installing a handler would replace that.
#[cfg(unix)]
fn inherited_ignore(kind: SignalKind) -> bool {
    // SAFETY: a null `act` only reads the current action into `current`.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(kind.as_raw_value(), std::ptr::null(), &mut current) == 0
            && current.sa_sigaction == libc::SIG_IGN
    }
}

fn exit_code(signal: i32) -> i32 {
    SIGNAL_EXIT_BASE + signal
}

#[cfg(all(test, unix))]
mod tests {
    use test_case::test_case;

    use super::*;

    #[test_case(SignalKind::interrupt(), 130 ; "sigint")]
    #[test_case(SignalKind::terminate(), 143 ; "sigterm")]
    fn exits_as_a_shell_reports_the_signal(kind: SignalKind, expected: i32) {
        assert_eq!(exit_code(kind.as_raw_value()), expected);
    }

    /// One test, so no other thread flips the disposition between a set and
    /// its read.
    #[test]
    fn reads_whether_the_parent_ignored_the_signal() {
        for (action, ignored) in [(libc::SIG_IGN, true), (libc::SIG_DFL, false)] {
            // SAFETY: SIGUSR1 is not watched or handled anywhere else in maki.
            unsafe { libc::signal(SignalKind::user_defined1().as_raw_value(), action) };

            assert_eq!(inherited_ignore(SignalKind::user_defined1()), ignored);
        }
    }
}
