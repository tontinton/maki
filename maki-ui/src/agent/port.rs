//! A session as its tab reaches it, whichever process runs it.

use maki_agent::InputId;
use maki_protocol::{
    ApiError, CancelTarget, Command, CommandAck, CommandKey, QueueItemId, ResumePoint, Subscription,
};
use maki_providers::provider::BoxFuture;
use maki_server::persist::Asked;
use maki_server::{LocalPost, LocalSession, LocalWork};

use super::shared_queue::mint_key;

pub(crate) type Acked = Result<CommandAck, ApiError>;

/// A command that changes nothing, for its answer. The host keeps that under the key, which
/// then does nothing else any more.
pub(super) fn nothing() -> Command {
    let item = QueueItemId(mint_key().0);
    Command::Cancel {
        target: CancelTarget::Item { item },
    }
}

/// What a tab asks of its session. What only a session of this process can do has
/// a default that does nothing.
pub(crate) trait SessionPort: Send + Sync {
    /// Takes its place in line before this returns, so commands act in the order
    /// posted. In this process the run in flight has it by then too. The future is only
    /// the answer, and dropping it takes nothing back.
    ///
    /// `local` is what the tab built itself. Any other process has only the command.
    ///
    /// [`ApiError::Transport`] says that the command got lost on the way. If the host may
    /// have it, that comes behind all the host told of it.
    fn post(
        &self,
        key: CommandKey,
        command: Command,
        local: Option<LocalWork>,
    ) -> BoxFuture<'static, Acked>;

    /// [`Self::post`] for several at once, in one step where that is possible.
    fn post_all(&self, posts: Vec<LocalPost>) -> Vec<BoxFuture<'static, Acked>> {
        let posts = posts.into_iter();
        posts
            .map(|post| self.post(post.key, post.command, post.local))
            .collect()
    }

    /// See [`LocalSession::ask_for`].
    fn ask_for(&self, _asked: Asked) {}

    /// The tab goes and posts no prompt any more. Returns the newest run of the session,
    /// if the tab and its host number them alike.
    fn leave(&self) -> Option<InputId>;

    /// The tab's stream ended without an end of the session, and goes on from
    /// `resume`. This takes for as long as the host is out of reach, and fails only
    /// if the tab never hears of the session again.
    fn resubscribe(&self, resume: ResumePoint) -> BoxFuture<'_, Result<Subscription, ApiError>>;
}

impl SessionPort for LocalSession {
    fn post(
        &self,
        key: CommandKey,
        command: Command,
        local: Option<LocalWork>,
    ) -> BoxFuture<'static, Acked> {
        Box::pin(self.post(key, command, local))
    }

    fn post_all(&self, posts: Vec<LocalPost>) -> Vec<BoxFuture<'static, Acked>> {
        let acks = self.post_all(posts).into_iter();
        acks.map(|ack| Box::pin(ack) as _).collect()
    }

    fn ask_for(&self, asked: Asked) {
        self.ask_for(asked);
    }

    fn leave(&self) -> Option<InputId> {
        Some(self.withdraw())
    }

    fn resubscribe(&self, resume: ResumePoint) -> BoxFuture<'_, Result<Subscription, ApiError>> {
        Box::pin(self.resubscribe(resume))
    }
}
