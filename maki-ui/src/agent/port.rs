//! A session as its tab reaches it, whichever process runs it.

use std::collections::HashSet;
use std::sync::Arc;

use maki_agent::{InputId, SessionControl};
use maki_protocol::{ApiError, Command, CommandAck, CommandKey, ResumePoint, Subscription};
use maki_providers::provider::BoxFuture;
use maki_server::persist::Asked;
use maki_server::{LocalPost, LocalSession, LocalWork};

pub(crate) type Acked = Result<CommandAck, ApiError>;

/// What a tab asks of its session. What only a session of this process can do has
/// a default that does nothing.
pub(crate) trait SessionPort: Send + Sync {
    /// Takes its place in line before this returns, so commands act in the order
    /// posted. In this process the run in flight has it by then too. The future is only
    /// the answer, and dropping it takes nothing back.
    ///
    /// `local` is what the tab built itself. Any other process has only the command.
    ///
    /// [`ApiError::Transport`] says that the command got lost on the way, or with a host
    /// that restarted. Then it comes behind all the next one told.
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

    /// See [`LocalSession::inbox`].
    fn inbox(&self, _call: &str) -> Option<Arc<SessionControl>> {
        None
    }

    /// The tab goes and posts no prompt any more. Returns the newest run of the session,
    /// if the tab and its host number them alike.
    fn leave(&self) -> Option<InputId>;

    /// The tab's stream ended without an end of the session, and goes on from
    /// `resume`. This takes for as long as the host is out of reach, and fails only
    /// if the tab never hears of the session again.
    ///
    /// On a host that restarted, which says so by another epoch, nothing goes out until the
    /// tab called [`Self::restarted`].
    fn resubscribe(&self, resume: ResumePoint) -> BoxFuture<'_, Result<Subscription, ApiError>>;

    /// What was posted and never went out, so no host has seen it. A session of this process
    /// has all at once.
    fn unsent(&self) -> HashSet<CommandKey> {
        HashSet::new()
    }

    /// The tab read all that the host which restarted has. What it posted goes out
    /// now, but for the prompts that went to the last host, which the tab names in `again` if
    /// it wants them still. Those go out oldest first, ahead of what is [`Self::unsent`].
    /// Returns their answers to come, in their order. No session of this process outlives its
    /// host.
    fn restarted(&self, _again: Vec<(CommandKey, Command)>) -> Vec<BoxFuture<'static, Acked>> {
        Vec::new()
    }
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

    fn inbox(&self, call: &str) -> Option<Arc<SessionControl>> {
        self.inbox(call)
    }

    fn leave(&self) -> Option<InputId> {
        Some(self.withdraw())
    }

    fn resubscribe(&self, resume: ResumePoint) -> BoxFuture<'_, Result<Subscription, ApiError>> {
        Box::pin(self.resubscribe(resume))
    }
}
