//! A session as its tab reaches it, whichever process runs it.

use std::collections::HashSet;

use maki_protocol::{ApiError, Command, CommandAck, CommandKey, ResumePoint, Subscription};
use maki_providers::provider::BoxFuture;

pub(crate) type Acked = Result<CommandAck, ApiError>;

/// What a tab asks of its session. What has a default is about a host that goes away, which
/// most tests have no need of.
pub(crate) trait SessionPort: Send + Sync {
    /// Takes its place in line before this returns, so commands act in the order
    /// posted. The future is only the answer, and dropping it takes nothing back.
    ///
    /// [`ApiError::Transport`] says that the command got lost on the way, or with a host
    /// that restarted. Then it comes behind all the next one told.
    fn post(&self, key: CommandKey, command: Command) -> BoxFuture<'static, Acked>;

    /// The tab goes and posts no prompt any more.
    fn leave(&self);

    /// The tab's stream ended without an end of the session, and goes on from
    /// `resume`. This takes for as long as the host is out of reach, and fails only
    /// if the tab never hears of the session again.
    ///
    /// On a host that restarted, which says so by another epoch, nothing goes out until the
    /// tab called [`Self::restarted`].
    fn resubscribe(&self, resume: ResumePoint) -> BoxFuture<'_, Result<Subscription, ApiError>>;

    /// What was posted and never went out, so no host has seen it.
    fn unsent(&self) -> HashSet<CommandKey> {
        HashSet::new()
    }

    /// The tab read all that the host which restarted has. What it posted goes out
    /// now, but for the prompts that went to the last host, which the tab names in `again` if
    /// it wants them still. Those go out oldest first, ahead of what is [`Self::unsent`].
    /// Returns their answers to come, in their order.
    fn restarted(&self, _again: Vec<(CommandKey, Command)>) -> Vec<BoxFuture<'static, Acked>> {
        Vec::new()
    }
}
