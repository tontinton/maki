//! Terminal input as a stream the event loop selects on together with its
//! channels. Nothing reads the terminal while the loop is not polling, which
//! is what lets an editor or a suspended shell own the tty.

use std::future::pending;
use std::io;
use std::time::Duration;

use crossterm::event::{self, Event, EventStream, KeyEventKind, MouseEventKind};
use futures::StreamExt;
use tracing::warn;

/// Whether nothing reads {event}: a terminal reports pointer motion whenever
/// the mouse moves and key releases change nothing, so neither is handed to
/// the loop. They must not cost a wake, a message or a frame.
pub(crate) fn is_ignored(event: &Event) -> bool {
    match event {
        Event::Mouse(m) => m.kind == MouseEventKind::Moved,
        Event::Key(k) => k.kind != KeyEventKind::Press,
        _ => false,
    }
}

pub(crate) struct InputReader {
    /// `None` while paused, so no reader waits on the tty.
    stream: Option<EventStream>,
}

impl InputReader {
    /// Fails where the terminal cannot be watched, such as a piped stdin on
    /// macOS, which `EventStream::new` would panic on instead.
    pub(crate) fn new() -> io::Result<Self> {
        event::poll(Duration::ZERO)?;
        Ok(Self {
            stream: Some(EventStream::new()),
        })
    }

    /// The next event the app can act on, or `None` once terminal input ends
    /// or fails. Never ready while paused.
    pub(crate) async fn next(&mut self) -> Option<Event> {
        let Some(stream) = self.stream.as_mut() else {
            return pending().await;
        };
        loop {
            let event = stream
                .next()
                .await?
                .inspect_err(|e| warn!(error = %e, "terminal input read failed"))
                .ok()?;
            if !is_ignored(&event) {
                return Some(event);
            }
        }
    }

    /// An event already waiting, without blocking: for coalescing a burst
    /// while one of its events is handled.
    pub(crate) fn try_next(&self) -> Option<Event> {
        while matches!(event::poll(Duration::ZERO), Ok(true)) {
            let event = event::read().ok()?;
            if !is_ignored(&event) {
                return Some(event);
            }
        }
        None
    }

    /// Hands the tty to another process (editor, suspended shell): dropping
    /// the stream tells its reader to stop waiting on the terminal, and a
    /// fresh one takes over when the guard drops. The reader is signalled,
    /// not joined, so a key arriving in the microseconds before it stops is
    /// kept for after the resume rather than reaching the other process.
    pub(crate) fn pause(&mut self) -> PauseGuard<'_> {
        self.stream = None;
        PauseGuard(self)
    }
}

pub(crate) struct PauseGuard<'a>(&'a mut InputReader);

impl Drop for PauseGuard<'_> {
    fn drop(&mut self) {
        self.0.stream = Some(EventStream::new());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, MouseEvent};
    use test_case::test_case;

    const MOTION_DROPPED: &str = "pointer motion must not wake the loop";
    const RELEASE_DROPPED: &str = "a key release changes nothing";
    const PRESS_KEPT: &str = "a key press is handled";
    const CLICK_KEPT: &str = "a click is handled";

    fn mouse(kind: MouseEventKind) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column: 1,
            row: 1,
            modifiers: crossterm::event::KeyModifiers::NONE,
        })
    }

    #[test_case(mouse(MouseEventKind::Moved), true ; "motion")]
    #[test_case(Event::Key(KeyEvent::new(KeyCode::Char('x'), crossterm::event::KeyModifiers::NONE)), false ; "press")]
    #[test_case(Event::Key(KeyEvent { kind: KeyEventKind::Release, ..KeyEvent::new(KeyCode::Char('x'), crossterm::event::KeyModifiers::NONE) }), true ; "release")]
    #[test_case(mouse(MouseEventKind::Down(crossterm::event::MouseButton::Left)), false ; "click")]
    fn only_events_the_app_reads_wake_it(event: Event, ignored: bool) {
        let reason = match (ignored, &event) {
            (true, Event::Mouse(_)) => MOTION_DROPPED,
            (true, _) => RELEASE_DROPPED,
            (false, Event::Key(_)) => PRESS_KEPT,
            (false, _) => CLICK_KEPT,
        };
        assert_eq!(is_ignored(&event), ignored, "{reason}");
    }
}
