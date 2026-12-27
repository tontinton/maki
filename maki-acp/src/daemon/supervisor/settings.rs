//! What each session runs with, kept so that the worker that takes it over
//! starts it the same. A host reads some of it back from storage at a `Resume`, but
//! only as the last run had it, and never `yolo`.

use maki_protocol::{
    ApiError, Command, CommandKey, ConfigChange, OpenSession, RejectCode, SessionApi, SessionId,
    SessionInfo, SessionView, StartConfig, Subscription,
};
use maki_storage::id::MakiId;
use tracing::warn;

use super::{Inner, Placed, Worker, reader};
use crate::connection::lock;

impl Placed {
    fn set(&mut self, change: ConfigChange) {
        let config = &mut self.config;
        match change {
            ConfigChange::Model { model } => config.model = Some(model),
            ConfigChange::Mode { mode } => config.mode = Some(mode),
            ConfigChange::Thinking { thinking } => config.thinking = thinking,
            ConfigChange::Fast { on } => config.fast = Some(on),
            ConfigChange::Yolo { on } => config.yolo = Some(on),
            ConfigChange::Workflow { on } => self.workflow = Some(on),
            // Read back from storage.
            ConfigChange::ContextWindow { .. } | ConfigChange::Unknown(_) => {}
        }
    }

    /// The last word of the worker that ran it. Only that one knows the plan file
    /// it made for a client that named none. A model that answered stays, also
    /// when nobody picked it and the config names another by now. The rest
    /// follows the config unless a client set it. What one did set is what the
    /// worker says too, since it may have taken a model back that it could not
    /// connect, and the answers to two clients may have crossed on their way here.
    pub(super) fn settle(&mut self, view: &SessionView) {
        let Some(last) = &view.config else {
            return;
        };
        let has_answered = !view.root.transcript.is_empty();
        let config = &mut self.config;
        config.mode = Some(last.mode.clone());
        if has_answered || config.model.is_some() {
            config.model = Some(last.model.clone());
        }
        if config.thinking.is_some() {
            config.thinking.clone_from(&last.thinking);
        }
        config.fast = config.fast.map(|_| last.fast);
        config.yolo = config.yolo.map(|_| last.yolo);
        self.workflow = self.workflow.map(|_| last.workflow);
    }
}

impl Inner {
    /// The session's worker took `change` from a client.
    pub(super) fn note(&self, session: &SessionId, change: ConfigChange) {
        if let Some(placed) = lock(&self.state).sessions.get_mut(session) {
            placed.set(change);
        }
    }
}

/// Opens what `request` makes of `config`. The worker may have read a config that
/// has the model no more, and a session on another one beats none at all. A `Resume`
/// then tries the model of the last run, and tells the user if that is gone too.
pub(super) async fn open(
    worker: &Worker,
    config: &StartConfig,
    request: impl Fn(StartConfig) -> OpenSession,
) -> Result<SessionInfo, ApiError> {
    let opened = worker.host.open(request(config.clone())).await;
    let Err(ApiError::Rejected {
        code: RejectCode::UnknownModel,
        message,
    }) = &opened
    else {
        return opened;
    };
    warn!(folder = %worker.folder.display(), %message, "a session goes on with another model");
    let config = StartConfig {
        model: None,
        ..config.clone()
    };
    worker.host.open(request(config)).await
}

/// No open can say it.
pub(super) async fn set_workflow(
    worker: &Worker,
    session: &SessionId,
    on: bool,
) -> Result<(), ApiError> {
    let Subscription { id, events, .. } = worker.host.subscribe(reader(session)).await?;
    let key = CommandKey(MakiId::generate().to_string());
    let change = ConfigChange::Workflow { on };
    let set = worker.host.send(&id, key, Command::Config { change }).await;
    let detached = worker.host.detach(&id).await;
    drop(events);
    set.and(detached)
}
