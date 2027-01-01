//! How the host reaches a live session: whatever it wants is done on the session's driver, in
//! the order it was asked for.

use std::path::PathBuf;
use std::sync::Arc;

use futures::future::join;
use maki_agent::SessionEndReason;
use maki_config::ModelPolicy;
use maki_config::project::TrustState;
use maki_protocol::{
    ApiError, Command, CommandAck, CommandKey, ConfigChange, EndReason, SessionId, SessionTotals,
    SubscriptionId,
};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{Mutex, oneshot};

use super::acks::Reply;
use super::driver::{Driver, Resolved};
use super::paths::Plans;
use super::{ended, resolve_model};
use crate::persist::WeakRecorder;
use crate::runtime::Passing;

pub(super) type Request = Box<dyn FnOnce(&mut Driver) + Send>;

#[derive(Clone)]
pub(super) struct Hosted {
    /// The id as whoever opened the session spelled it, a uuid too, which its clients know it
    /// by.
    pub(super) name: SessionId,
    pub(super) cwd: PathBuf,
    pub(super) history_cwd: Option<PathBuf>,
    pub(super) requests: UnboundedSender<Request>,
    /// Checks a `ConfigChange::Model` before the driver takes it, since
    /// warming the catalog can take a while.
    pub(super) model_policy: Arc<ModelPolicy>,
    pub(super) plans: Arc<Plans>,
    /// Of its folder as the session opened, which is what its user was told.
    pub(super) trust: Arc<TrustState>,
    /// Held by one `send` from resolving its command until the driver has it,
    /// so the session applies commands in the order they were sent.
    pub(super) sends: Arc<Mutex<()>>,
    /// For a host that goes while the session hangs.
    pub(super) recorder: WeakRecorder,
    /// See [`SessionRuntime::passing`].
    ///
    /// [`SessionRuntime::passing`]: crate::runtime::SessionRuntime::passing
    pub(super) passing: Passing,
}

impl Hosted {
    pub(super) fn live(&self) -> bool {
        !self.requests.is_closed()
    }

    /// What `act` answers, now or later.
    pub(super) async fn ask<T: Send + 'static>(
        &self,
        act: impl FnOnce(&mut Driver, oneshot::Sender<T>) + Send + 'static,
    ) -> Result<T, ApiError> {
        let (reply, answer) = oneshot::channel();
        self.tell(move |driver| act(driver, reply))?;
        self.answered(answer).await
    }

    /// Nobody waits for it.
    pub(super) fn tell(
        &self,
        act: impl FnOnce(&mut Driver) + Send + 'static,
    ) -> Result<(), ApiError> {
        let sent = self.requests.send(Box::new(act));
        sent.map_err(|_| ended(&self.name))
    }

    /// A read.
    pub(super) async fn look<T: Send + 'static>(
        &self,
        look: impl FnOnce(&Driver) -> T + Send + 'static,
    ) -> Result<T, ApiError> {
        self.ask(move |driver, reply| {
            let _ = reply.send(look(driver));
        })
        .await
    }

    /// Answered with the final totals once the session ended.
    pub(super) async fn close(
        &self,
        plugins: SessionEndReason,
        reason: EndReason,
    ) -> Result<SessionTotals, ApiError> {
        self.ask(move |driver, reply| driver.close(plugins, reason, reply))
            .await
    }

    /// Hands `command` to the session with what it names looked up, and answers where its
    /// ack comes, see [`LocalHost::send`].
    ///
    /// [`LocalHost::send`]: super::LocalHost
    pub(super) async fn take(
        &self,
        by: SubscriptionId,
        key: CommandKey,
        command: Command,
    ) -> Result<oneshot::Receiver<Result<CommandAck, ApiError>>, ApiError> {
        // Looked up while it waits its turn, so the paths of many clients hold
        // up a command behind them no longer than one does.
        let (_in_order, path) = join(self.sends.lock(), self.plans.look_up(&command)).await;
        let model = match &command {
            Command::Config {
                change: ConfigChange::Model { model },
            } => Some(resolve_model(model, &self.model_policy).await?),
            _ => None,
        };
        let (reply, acked): (Reply, _) = oneshot::channel();
        self.tell(move |driver| {
            driver.on_command(by, key, command, Resolved { model, path }, reply)
        })?;
        Ok(acked)
    }

    pub(super) async fn answered<T>(&self, answer: oneshot::Receiver<T>) -> Result<T, ApiError> {
        let told = answer_of(&self.requests, answer).await;
        told.ok_or_else(|| ended(&self.name))
    }
}

/// A request that was on its way as the session's task went is dropped by nobody while
/// somebody may still send others, so its answer alone would be waited for in vain.
async fn answer_of<T>(
    requests: &UnboundedSender<Request>,
    mut answer: oneshot::Receiver<T>,
) -> Option<T> {
    tokio::select! {
        biased;
        told = &mut answer => told.ok(),
        () = requests.closed() => answer.try_recv().ok(),
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt;
    use test_case::test_case;
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;

    /// The task of the session goes while a request is on its way. Whoever waits hears that
    /// the session ended, or the answer if that was sent just before.
    #[test_case(false ; "unread")]
    #[test_case(true ; "answered_last")]
    #[tokio::test]
    async fn a_request_to_a_session_that_is_gone_is_answered(is_told: bool) {
        let (requests, inbox) = unbounded_channel();
        let (reply, answer) = oneshot::channel();
        drop(inbox);
        // The queue has it still.
        let mut unread = Some(reply);
        if is_told {
            let _ = unread.take().unwrap().send(());
        }

        let told = answer_of(&requests, answer).now_or_never();

        assert_eq!(told, Some(is_told.then_some(())));
    }
}
