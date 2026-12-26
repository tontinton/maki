//! `Command::Reload`. It lets the folder's worker go, as a trust change does, and
//! the next one reads config, plugins, `.env` and credentials anew. No worker
//! hears of the command, since none could answer once it is gone.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures::future::try_join_all;
use maki_protocol::{
    ApiError, Command, CommandAck, CommandKey, HostInfo, LiveState, RejectCode, SessionApi,
    SessionId, SessionInfo, SessionSummary, SessionView, Subscription, SubscriptionId, feature,
};
use maki_server::FEATURE_VERSION;
use maki_storage::id::MakiId;
use tokio::time::{Instant, timeout};

use super::{
    DRAINING, Inner, LIST_WAIT, SENDS_WAIT, State, Worker, live_only, read, reader, restarting,
    transport,
};
use crate::connection::lock;

const RELOADED: &str = "a client reloads it";
const KEY_REUSED: &str = "the key was sent before with another command";
const CUTS_WORK: &str = "a reload would cut the work of sessions in the folder";
const ON_ITS_WAY: &str =
    "a reload would cut a command, an open or a login on its way to the folder's worker";
const SAYS_NOTHING: &str = "the folder's worker did not say in time what a reload would cut";

pub(super) fn with_reload(mut host: HostInfo) -> HostInfo {
    host.features
        .insert(feature::RELOAD.to_owned(), FEATURE_VERSION);
    host
}

/// What a worker says of a session, as a client that reaches it through the daemon
/// has it.
pub(super) fn served(info: SessionInfo) -> SessionInfo {
    SessionInfo {
        host: with_reload(info.host),
        ..info
    }
}

impl Inner {
    /// Acks once `worker` is on its way out, so whatever is opened from then on
    /// runs in the next one. Whoever finds it on its way out already gets what it
    /// asked for as well, as long as the next one has yet to start: that one
    /// reads all that was there when the command came.
    pub(super) async fn reload(
        self: &Arc<Self>,
        worker: &Arc<Worker>,
        session: &SessionId,
        key: CommandKey,
        force: bool,
    ) -> Result<CommandAck, ApiError> {
        {
            let state = lock(&self.state);
            if let Some(resent) = state.reloaded(session, &key, force) {
                return resent;
            }
            if state.draining {
                return Err(transport(DRAINING));
            }
            if worker.is_retiring() && state.folders.contains_key(&worker.folder) {
                return Err(restarting(worker));
            }
        }
        let decided = match force {
            true => Ok(lock(&self.state).let_go(worker, RELOADED)),
            false => self.let_go_if_idle(worker).await,
        };
        let is_first = match decided {
            // Another one went first and took the answers along.
            Err(_) if worker.is_retiring() => false,
            decided => decided?,
        };
        if let Some(placed) = lock(&self.state).sessions.get_mut(session) {
            placed.reloads.insert(key, force);
        }
        if is_first {
            tokio::spawn(Arc::clone(self).wind_down(Arc::clone(worker)));
        }
        Ok(CommandAck::Accepted)
    }

    /// Nothing starts between the look at the sessions and the end of the worker:
    /// no command goes to it, no session wakes by itself, and one that a client
    /// opens meanwhile makes this fail. Returns whether this call let it go.
    async fn let_go_if_idle(&self, worker: &Arc<Worker>) -> Result<bool, ApiError> {
        // Most refusals end here, and hold up no command of a busy folder.
        in_time(refuse_if_at_work(worker)).await?;
        let Ok(_quiet) = timeout(SENDS_WAIT, worker.sends.write()).await else {
            return Err(still_running(ON_ITS_WAY.into()));
        };
        if worker.is_retiring() {
            return Ok(false);
        }
        let asked = Instant::now();
        let mut holds = Vec::new();
        let looked = async {
            hold_wakes(worker, &mut holds).await?;
            refuse_if_at_work(worker).await
        };
        let decided = match in_time(looked).await {
            Ok(()) => self.let_go_unless_used(worker, asked),
            Err(refused) => Err(refused),
        };
        if decided.is_err() {
            tokio::spawn(release(Arc::clone(worker), holds));
        }
        decided
    }

    /// Under the lock every open takes to get hold of the worker.
    fn let_go_unless_used(&self, worker: &Worker, since: Instant) -> Result<bool, ApiError> {
        let mut state = lock(&self.state);
        if state.draining {
            return Err(transport(DRAINING));
        }
        let has_newcomer = state
            .sessions
            .values()
            .any(|placed| placed.lives_on(worker.id) && placed.opened > since);
        if has_newcomer || worker.in_use.load(Ordering::Acquire) > 0 {
            return Err(still_running(ON_ITS_WAY.into()));
        }
        Ok(state.let_go(worker, RELOADED))
    }
}

impl State {
    fn reloaded(
        &self,
        session: &SessionId,
        key: &CommandKey,
        force: bool,
    ) -> Option<Result<CommandAck, ApiError>> {
        let sent = *self.sessions.get(session)?.reloads.get(key)?;
        Some(match sent == force {
            true => Ok(CommandAck::Accepted),
            false => Err(ApiError::Rejected {
                code: RejectCode::KeyReused,
                message: KEY_REUSED.into(),
            }),
        })
    }
}

async fn in_time<T>(asked: impl Future<Output = Result<T, ApiError>>) -> Result<T, ApiError> {
    let answered = timeout(LIST_WAIT, asked).await;
    answered.unwrap_or_else(|_| Err(still_running(SAYS_NOTHING.into())))
}

async fn refuse_if_at_work(worker: &Worker) -> Result<(), ApiError> {
    let sessions = worker.host.list(live_only()).await?;
    let looks = sessions.iter().map(|session| is_at_work(worker, session));
    let looks = try_join_all(looks).await?;
    match looks.into_iter().filter(|at_work| *at_work).count() {
        0 => Ok(()),
        at_work => Err(still_running(format!("{CUTS_WORK}: {at_work}"))),
    }
}

/// A listing tells of runs and of `!`, and also of work the session was only
/// handed. Only the fold tells of what runs in the background. It is read after
/// the listing: with no run left to start more, that can only end.
async fn is_at_work(worker: &Worker, session: &SessionSummary) -> Result<bool, ApiError> {
    if session.state != Some(LiveState::Idle) {
        return Ok(true);
    }
    let view = match read(worker, &session.id).await {
        Ok((sub, events, view)) => {
            // Refused by a session that ended meanwhile.
            let _ = worker.host.detach(&sub).await;
            drop(events);
            view
        }
        Err(error) if has_ended(&error) => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(view.state() != LiveState::Idle || has_background(&view))
}

/// Calls that moved off their turn, those of subagents too, and subagents that
/// run on, or that a plugin keeps open.
fn has_background(view: &SessionView) -> bool {
    let mut calls = view
        .children
        .values()
        .flat_map(|child| child.calls.values());
    !view.background.is_empty()
        || view.subagents.values().any(|child| child.ended.is_none())
        || calls.any(|state| state.call.backgrounded)
}

/// `holds` gets the subscription of each hold. A hold outlives its stream, so
/// nobody has to read those.
async fn hold_wakes(worker: &Worker, holds: &mut Vec<SubscriptionId>) -> Result<(), ApiError> {
    for session in worker.host.list(live_only()).await? {
        let id = match worker.host.subscribe(reader(&session.id)).await {
            Ok(Subscription { id, .. }) => id,
            Err(error) if has_ended(&error) => continue,
            Err(error) => return Err(error),
        };
        holds.push(id.clone());
        let key = CommandKey(MakiId::generate().to_string());
        let hold = Command::HoldWakes { on: true };
        match worker.host.send(&id, key, hold).await {
            Err(error) if !has_ended(&error) => return Err(error),
            _ => {}
        }
    }
    Ok(())
}

/// What a session answers that ended after it was listed, which has nothing left
/// to lose.
fn has_ended(error: &ApiError) -> bool {
    matches!(
        error,
        ApiError::Ended { .. } | ApiError::NotFound { .. } | ApiError::NotSubscribed { .. }
    )
}

async fn release(worker: Arc<Worker>, holds: Vec<SubscriptionId>) {
    for hold in holds {
        // Refused by a session that ended meanwhile, which holds nothing.
        let _ = worker.host.detach(&hold).await;
    }
}

fn still_running(message: String) -> ApiError {
    ApiError::Rejected {
        code: RejectCode::StillRunning,
        message,
    }
}
