//! A session as its tab reaches it, whichever process runs it.

use maki_protocol::{ApiError, Command, CommandAck, CommandKey, ResumePoint, Subscription};
use maki_providers::provider::BoxFuture;

pub(crate) type Acked = Result<CommandAck, ApiError>;

/// What a tab asks of its session.
pub(crate) trait SessionPort: Send + Sync {
    /// Takes its place in line before this returns, so commands act in the order
    /// posted. The future is only the answer, and dropping it takes nothing back.
    ///
    /// [`ApiError::Transport`] says that the command got lost on the way, or with its host.
    fn post(&self, key: CommandKey, command: Command) -> BoxFuture<'static, Acked>;

    /// The tab goes and posts no prompt any more.
    fn leave(&self);

    /// The tab's stream ended without an end of the session, and goes on from
    /// `resume`. This takes for as long as the host is out of reach, and fails only
    /// if the tab never hears of the session again. So it does for one whose host ended, as
    /// the next one has a log of its own.
    fn resubscribe(&self, resume: ResumePoint) -> BoxFuture<'_, Result<Subscription, ApiError>>;
}

#[cfg(test)]
pub(crate) mod tests {
    use std::future::pending;
    use std::sync::{Arc, Mutex};

    use maki_server::persist::Draft;
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;
    use crate::agent::shared_queue::{Posted, QueueFeed, Start, TabQueue, queue};
    use crate::app::session_state::blank_config;

    const MODEL: &str = "test-model";

    /// Takes note of what the host gets, and never answers.
    #[derive(Default)]
    pub(crate) struct Takes(pub(crate) Mutex<Vec<Command>>);

    impl SessionPort for Takes {
        fn post(&self, _: CommandKey, command: Command) -> BoxFuture<'static, Acked> {
            self.0.lock().unwrap().push(command);
            Box::pin(pending())
        }

        fn leave(&self) {}

        fn resubscribe(&self, _: ResumePoint) -> BoxFuture<'_, Result<Subscription, ApiError>> {
            Box::pin(pending())
        }
    }

    /// The queue of a tab on a session `host` runs, which has nothing yet.
    pub(crate) fn queue_to(
        host: Arc<dyn SessionPort>,
    ) -> (TabQueue, QueueFeed, UnboundedReceiver<Posted>) {
        queue(Start {
            host,
            config: blank_config(MODEL.into()),
            draft: Draft::default(),
        })
    }
}
