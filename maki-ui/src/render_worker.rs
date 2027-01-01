//! Queues rendering the UI thread would otherwise block on, and lets callers
//! discard stale results by ID.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use crate::components::code_view::{self, RenderLimits};
use crate::markdown::text_to_lines;
use crate::theme;
use crate::wrap;
use maki_agent::{ToolInput, ToolOutput};
use ratatui::style::Style;
use ratatui::text::Line;

static NEXT_JOB_ID: AtomicU64 = AtomicU64::new(0);

/// Lays out a tool's content with its code highlighted, off the UI thread.
pub fn tool_lines(
    tool_input: Option<Arc<ToolInput>>,
    tool_output: Option<Arc<ToolOutput>>,
    limits: RenderLimits,
) -> Vec<Line<'static>> {
    code_view::render_tool_content(tool_input.as_deref(), tool_output.as_deref(), true, limits)
        .lines
}

/// A finished message body for the worker to lay out: markdown with the
/// styles and width the frame would paint it with.
pub struct BodyJob {
    pub text: String,
    pub prefix: &'static str,
    pub text_style: Style,
    pub prefix_style: Style,
    pub width: u16,
}

/// A body laid out off the UI thread.
pub struct Body {
    pub lines: Vec<Line<'static>>,
    /// Rows the lines take at [`Self::width`], counted on the worker so the
    /// frame that swaps them in measures nothing.
    pub rows: u16,
    pub width: u16,
    /// The theme palette the lines were painted with.
    pub theme_gen: u64,
}

/// Lays out a message body: markdown, code highlighting and its row count,
/// none of it on the frame's thread.
pub fn body(job: BodyJob) -> Body {
    let theme_gen = theme::generation();
    let lines = text_to_lines(
        &job.text,
        job.prefix,
        job.text_style,
        job.prefix_style,
        job.width,
        None,
    );
    Body {
        rows: wrap::total_rows(&lines, job.width),
        lines,
        width: job.width,
        theme_gen,
    }
}

/// Runs laid-out work on the highlight thread, the one place syntect runs,
/// and collects results without waiting. Each result carries the id
/// [`Self::send`] handed back, so a stale one can be told apart.
pub struct Worker<R> {
    result_tx: Sender<(u64, R)>,
    result_rx: Receiver<(u64, R)>,
}

impl<R: Send + 'static> Worker<R> {
    pub fn new() -> Self {
        let (result_tx, result_rx) = channel();
        Self {
            result_tx,
            result_rx,
        }
    }

    pub fn send(&self, job: impl FnOnce() -> R + Send + 'static) -> u64 {
        let id = NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed);
        let result_tx = self.result_tx.clone();
        maki_highlight::pool::spawn(move || {
            let _ = result_tx.send((id, job()));
        });
        id
    }

    pub fn try_recv(&self) -> Option<(u64, R)> {
        self.result_rx.try_recv().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    /// The highlight pool is process-global and shared with every other test in
    /// this binary, so a job can queue behind unrelated work under nextest.
    const RESULT_TIMEOUT: Duration = Duration::from_secs(60);
    const NO_RESULT: &str = "shared pool never returned the job";
    const UNEXPECTED_RESULT: &str = "worker received a result it did not submit";
    const PAYLOAD: u64 = 7;

    fn recv_result(worker: &Worker<u64>) -> (u64, u64) {
        worker
            .result_rx
            .recv_timeout(RESULT_TIMEOUT)
            .expect(NO_RESULT)
    }

    #[test]
    fn jobs_round_trip_through_the_shared_pool() {
        let worker = Worker::new();
        let id = worker.send(|| PAYLOAD);

        assert_eq!(recv_result(&worker), (id, PAYLOAD));
    }

    #[test]
    fn results_route_back_to_the_submitting_worker_with_its_own_id() {
        let first = Worker::new();
        let second = Worker::new();

        let first_id = first.send(|| PAYLOAD);
        let second_id = second.send(|| PAYLOAD + 1);
        assert_ne!(first_id, second_id);

        assert_eq!(recv_result(&first), (first_id, PAYLOAD));
        assert_eq!(recv_result(&second), (second_id, PAYLOAD + 1));

        // Both jobs have completed by now, so a stray result would already be queued.
        assert!(first.try_recv().is_none(), "{UNEXPECTED_RESULT}");
        assert!(second.try_recv().is_none(), "{UNEXPECTED_RESULT}");
    }
}
