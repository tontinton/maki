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
