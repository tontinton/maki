//! Writes of small state files that belong to no session, like the models the user picked.

use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;

use crate::{StateDir, blocking};

type Job = Box<dyn FnOnce(&StateDir) + Send>;

/// Each clone is the same writer. Once the last one is gone it still does what it was given,
/// as long as the runtime lives.
#[derive(Clone)]
pub struct StateWriter(UnboundedSender<Job>);

impl StateWriter {
    /// Spawns the task that writes, so it needs a runtime.
    pub fn new(dir: StateDir) -> Self {
        let (jobs, mut queued) = unbounded_channel::<Job>();
        tokio::spawn(async move {
            while let Some(job) = queued.recv().await {
                let dir = dir.clone();
                blocking(move || job(&dir)).await;
            }
        });
        Self(jobs)
    }

    /// Runs `job` off the caller's thread, after every job before it. So of two that write one
    /// file the last one wins.
    pub fn persist(&self, job: impl FnOnce(&StateDir) + Send + 'static) {
        let _ = self.0.send(Box::new(job));
    }

    /// Resolves once every job from before the call is done.
    pub async fn flush(&self) {
        let (done, reached) = oneshot::channel();
        self.persist(move |_| {
            let _ = done.send(());
        });
        // Fails if a job broke the task, and then there is nothing to wait for.
        let _ = reached.await;
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::model::{persist_model, push_recent, read_model, read_recents};

    const FIRST_PICK: &str = "test/first";
    const SECOND_PICK: &str = "test/second";

    #[tokio::test]
    async fn jobs_land_in_order_before_a_flush_returns() {
        let tmp = TempDir::new().unwrap();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        let writer = StateWriter::new(dir.clone());
        for spec in [FIRST_PICK, SECOND_PICK] {
            writer.persist(move |dir| {
                persist_model(dir, spec);
                push_recent(dir, spec);
            });
        }
        writer.flush().await;

        assert_eq!(read_model(&dir).as_deref(), Some(SECOND_PICK));
        assert_eq!(read_recents(&dir), [SECOND_PICK, FIRST_PICK]);
    }
}
