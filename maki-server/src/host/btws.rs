//! The side questions of a session (`/btw`), each answered outside the transcript. Each runs in
//! a task of its own, and the driver logs what it says.

use std::collections::HashMap;
use std::sync::Arc;

use maki_agent::ModelSlot;
use maki_agent::agent::live_snapshot;
use maki_protocol::{
    ApiError, BtwId, BtwUpdate, CommandAck, RejectCode, SessionEvent, SubscriptionId,
};
use maki_providers::RequestOptions;
use maki_storage::id::SessionRef;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio::task::{self, AbortHandle};

use super::log::EventLog;
use super::rejected;
use crate::services::btw::BtwRequest;

const NOT_RUNNING: &str = "no side question of the session runs under this id";
const CANCELLED: &str = "the side question was cancelled";
const RUNNING: &str = "a side question of the session already runs under this id";
const NEVER_CONNECTED: &str = "the session ended before it connected to its model";

pub(super) struct Btws {
    updates: UnboundedSender<Said>,
    updated: UnboundedReceiver<Said>,
    running: HashMap<BtwId, Running>,
}

type Said = (BtwId, BtwUpdate);

struct Running {
    task: AbortHandle,
    /// Who asked, so every update names the command that caused it.
    by: SubscriptionId,
}

/// The session a question is about.
pub(super) struct About {
    pub(super) connection: watch::Receiver<Option<Arc<ModelSlot>>>,
    pub(super) session: SessionRef,
    pub(super) opts: RequestOptions,
}

impl About {
    /// On the model the session runs on now, from the transcript its clients see. A session
    /// still connecting answers once it is connected.
    async fn request(mut self, question: String) -> Result<BtwRequest, String> {
        let connected = self.connection.wait_for(Option::is_some).await;
        let slot = connected.ok().and_then(|slot| slot.clone());
        let Some(slot) = slot else {
            return Err(NEVER_CONNECTED.into());
        };
        let Self { session, opts, .. } = self;
        let snapshot = live_snapshot(session.id());
        let built = task::spawn_blocking(move || {
            BtwRequest::new(
                snapshot.as_deref(),
                &question,
                Arc::clone(&slot.provider),
                slot.model.clone(),
                opts,
                session,
            )
        });
        built.await.map_err(|e| e.to_string())
    }
}

impl Default for Btws {
    fn default() -> Self {
        let (updates, updated) = unbounded_channel();
        Self {
            updates,
            updated,
            running: HashMap::new(),
        }
    }
}

impl Btws {
    pub(super) fn start(
        &mut self,
        id: BtwId,
        question: String,
        about: About,
        by: &SubscriptionId,
        log: &mut EventLog,
    ) -> Result<CommandAck, ApiError> {
        // Taking the id over would leave the running one unstoppable.
        if self.running.contains_key(&id) {
            return Err(rejected(RejectCode::InvalidValue, RUNNING));
        }
        let (updates, asked, name) = (self.updates.clone(), question.clone(), id.clone());
        let task = tokio::spawn(async move {
            let tell = |update| updates.send((name.clone(), update)).is_ok();
            match about.request(asked).await {
                Ok(request) => request.run(tell).await,
                Err(message) => {
                    tell(BtwUpdate::Failed { message });
                }
            }
        });
        let running = Running {
            task: task.abort_handle(),
            by: by.clone(),
        };
        self.running.insert(id.clone(), running);
        tell((id, BtwUpdate::Asked { question }), by, log);
        Ok(CommandAck::Accepted)
    }

    pub(super) fn cancel(
        &mut self,
        id: BtwId,
        by: &SubscriptionId,
        log: &mut EventLog,
    ) -> Result<CommandAck, ApiError> {
        let running = self.running.remove(&id);
        let running = running.ok_or_else(|| rejected(RejectCode::NotRunning, NOT_RUNNING))?;
        running.task.abort();
        let message = CANCELLED.into();
        tell((id, BtwUpdate::Failed { message }), by, log);
        Ok(CommandAck::Accepted)
    }

    /// Waits for good while none runs.
    pub(super) async fn heard(&mut self) -> Option<Said> {
        self.updated.recv().await
    }

    /// An update of a question cancelled meanwhile is dropped, so the cancel stays its last
    /// word.
    pub(super) fn hear(&mut self, said: Said, log: &mut EventLog) {
        let (id, update) = &said;
        let is_over = matches!(update, BtwUpdate::Done | BtwUpdate::Failed { .. });
        let by = match is_over {
            true => self.running.remove(id).map(|running| running.by),
            false => self.running.get(id).map(|running| running.by.clone()),
        };
        if let Some(by) = by {
            tell(said, &by, log);
        }
    }
}

fn tell((id, update): Said, by: &SubscriptionId, log: &mut EventLog) {
    log.publish(None, Some(by.clone()), SessionEvent::Btw { id, update });
}
