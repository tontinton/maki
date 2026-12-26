//! A tab on a session of another host. Its commands wait in an [`Outbox`] while the host
//! is out of reach, and its stream comes back once the host does.
//!
//! Such a tab has nothing its host does not tell it: no tap of the agents' events, no
//! file, no mailbox, and so no run of its own making. A prompt goes out as it was typed,
//! and the host expands a command in it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures::StreamExt;
use futures::stream::iter;
use maki_acp::{LinkState, Outbox, RemoteHost, may_have_acted};
use maki_agent::channel::try_recv;
use maki_agent::{CancelToken, CancelTrigger, InputId};
use maki_protocol::{
    ApiError, Command, CommandKey, DraftWriters, EventStream, RejectCode, ResumePoint, Sequenced,
    SessionApi, SessionEvent, SessionId, SessionView, SubscribeRequest, Subscription,
    SubscriptionId,
};
use maki_providers::provider::BoxFuture;
use maki_server::LocalWork;
use maki_server::persist::Asked;
use maki_storage::sessions::{SessionMeta, StoredThinking, StoredWriters};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::time::{Instant, sleep, timeout_at};
use tokio_util::task::AbortOnDropHandle;
use tracing::{debug, warn};

use super::host::{HostUpdate, TabHost};
use super::port::{Acked, SessionPort, nothing};
use super::settings::Said;
use super::shared_queue::{Start, TabQueue, mint_key, queue};
use super::tui_subscriber;

/// The wait after a subscribe a host in reach refused, as while it restarts the session.
const RETRY_AFTER: Duration = Duration::from_secs(1);
/// How long a tab that goes waits for the answers to what it posted. Many round trips to
/// a far host, and short enough for a user who quits.
const LEAVE_WAIT: Duration = Duration::from_secs(3);
const LEFT: &str = "the tab left before the host confirmed it";
const NOT_DONE: &str = "the link dropped, and the host did not do it";
const NO_CONFIG: &str = "the host told no settings of the session";

/// A session of `host`, for as long as a tab is on it.
struct RemotePort {
    host: Arc<RemoteHost>,
    session: SessionId,
    subscription: Mutex<SubscriptionId>,
    outbox: Arc<Outbox>,
    /// What the tab said last. A hold goes with its subscription, so each new one needs
    /// it said again.
    holds_wakes: AtomicBool,
    leaving: CancelTrigger,
}

/// A tab's end of a session on another host.
pub(crate) struct RemoteTab {
    pub(crate) queue: TabQueue,
    /// As [`TabSession::host_rx`](super::TabSession::host_rx).
    pub(crate) host_rx: UnboundedReceiver<HostUpdate>,
    task: AbortOnDropHandle<()>,
}

impl RemoteTab {
    /// A tab on `session`, which its host serves already, and the session as the host has
    /// it.
    pub(crate) async fn open(
        host: Arc<RemoteHost>,
        session: SessionId,
    ) -> Result<(Self, SessionView), ApiError> {
        let (subscription, view) = attach(&host, &session).await?;
        let Some(config) = view.config.clone() else {
            let message = NO_CONFIG.into();
            return Err(ApiError::Internal { message });
        };
        let port = Arc::new(RemotePort {
            outbox: Arc::new(Outbox::new(&host, &subscription)),
            host,
            session,
            subscription: Mutex::new(subscription.id.clone()),
            holds_wakes: AtomicBool::new(false),
            leaving: CancelToken::new().0,
        });
        let (queue, feed, posted) = queue(Some(Start {
            host: Arc::clone(&port) as _,
            config,
            said: said(&view),
        }));
        let (updates, host_rx) = unbounded_channel();
        let tab = TabHost::remote((feed, posted), updates);
        let task = AbortOnDropHandle::new(tokio::spawn(serve(tab, port, subscription)));
        let tab = Self {
            queue,
            host_rx,
            task,
        };
        Ok((tab, view))
    }

    /// The tab hears no more of the session: it left, the session is over or its host is
    /// gone for good.
    pub(crate) fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    /// The session goes on without the tab. Waits a moment for what was posted to get
    /// there, and returns what the user has to hear of the rest.
    pub(crate) async fn leave(mut self) -> Vec<String> {
        self.queue.close();
        if let Err(error) = self.task.await {
            warn!(%error, "the task of a remote tab failed");
        }
        let mut notes = Vec::new();
        while let Ok(update) = try_recv(&mut self.host_rx) {
            notes.extend(match update {
                HostUpdate::ItemGone { note, .. } | HostUpdate::Config { note } => note,
                HostUpdate::Refused { message }
                | HostUpdate::RewindSkipped { message }
                | HostUpdate::RewindLost { message, .. } => Some(message),
                HostUpdate::SubagentRefused { reason } => Some(reason),
                _ => None,
            });
        }
        // One Esc can stop several things.
        notes.dedup();
        notes
    }
}

async fn serve(mut tab: TabHost, port: Arc<RemotePort>, subscription: Subscription) {
    let (gives_up, is_over) = tokio::select! {
        biased;
        _ = tab.listen(&*port, subscription) => {
            let is_gone = matches!(*port.host.link().borrow(), LinkState::Gone(_));
            (Instant::now() + LEAVE_WAIT, !is_gone)
        }
        gives_up = port.wind_down() => (gives_up, false),
    };
    port.outbox.close(refused(LEFT));
    tab.settle(is_over).await;
    port.detach(gives_up).await;
}

/// Subscribes and reads the catch-up, which the subscription then tells once more.
async fn attach(
    host: &RemoteHost,
    session: &SessionId,
) -> Result<(Subscription, SessionView), ApiError> {
    let mut rebind = None;
    loop {
        let request = request(session, None, rebind);
        let mut subscription = host.subscribe(request).await?;
        let Some(told) = caught_up(&mut subscription.events).await else {
            rebind = Some(subscription.id);
            continue;
        };
        let mut view = SessionView::default();
        for event in &told {
            view.apply(event);
        }
        subscription.events = iter(told).chain(subscription.events).boxed();
        return Ok((subscription, view));
    }
}

/// `None` if the link was lost in the middle of it.
async fn caught_up(events: &mut EventStream) -> Option<Vec<Sequenced>> {
    let mut told = Vec::new();
    loop {
        let event = events.next().await?;
        let is_last = matches!(event.event, SessionEvent::ReplayComplete);
        told.push(event);
        if is_last {
            return Some(told);
        }
    }
}

fn request(
    session: &SessionId,
    resume: Option<ResumePoint>,
    rebind: Option<SubscriptionId>,
) -> SubscribeRequest {
    SubscribeRequest {
        session: session.clone(),
        subscriber: tui_subscriber(),
        resume,
        rebind,
    }
}

/// A tab that just opened has nothing to say the host did not tell it.
fn said(view: &SessionView) -> Said {
    let plan = view.plan_file.as_ref();
    let meta = SessionMeta {
        input_draft: Some(view.draft.clone()).filter(|draft| !draft.is_empty()),
        input_draft_writers: view.draft_writers.as_ref().map(|writers| match writers {
            DraftWriters::Agent => StoredWriters::Agent,
            DraftWriters::Unvouched | DraftWriters::Unknown(_) => StoredWriters::Unknown,
        }),
        plan_path: plan.map(|plan| plan.path.to_string_lossy().into_owned()),
        plan_written: plan.is_some_and(|plan| plan.shown),
        ..SessionMeta::default()
    };
    // Nobody hears of it, see [`SessionPort::ask_for`].
    let asked = Asked {
        thinking: StoredThinking::Off,
        thinking_explicit: false,
        fast: false,
    };
    Said::starting(&meta, asked)
}

fn refused(message: impl Into<String>) -> ApiError {
    ApiError::Transport {
        message: message.into(),
    }
}

/// What the host answered to `command`, which the link took. It must not act this late if
/// it did not yet, so its key is used up first: one the host acted on it refuses for
/// anything else, and then it answers the command without doing it again. A host that
/// restarted since knows no key, and then only its session shows what was done.
async fn ask_again(outbox: &Outbox, key: CommandKey, command: Command) -> Acked {
    loop {
        match outbox.post(key.clone(), nothing()).await {
            Ok(_) => return Err(refused(NOT_DONE)),
            Err(ApiError::Rejected {
                code: RejectCode::KeyReused,
                ..
            }) => {}
            // Nobody heard, so the host may have done it.
            Err(error) => return Err(error),
        }
        match outbox.post(key.clone(), command.clone()).await {
            Err(ApiError::Transport { .. }) => {}
            acked => return acked,
        }
    }
}

impl RemotePort {
    fn subscription(&self) -> MutexGuard<'_, SubscriptionId> {
        self.subscription
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn subscribed(&self, subscription: &Subscription) {
        *self.subscription() = subscription.id.clone();
        self.outbox.subscribed(subscription);
        if self.holds_wakes.load(Ordering::Acquire) {
            let hold = Command::HoldWakes { on: true };
            drop(self.outbox.post(mint_key(), hold));
        }
    }

    /// Whether no later try finds the session either.
    fn is_over(&self, error: &ApiError) -> bool {
        matches!(error, ApiError::Ended { .. } | ApiError::NotFound { .. })
            || matches!(*self.host.link().borrow(), LinkState::Gone(_))
    }

    /// Resolves once the tab left and all it posted is answered, or it waited for long
    /// enough. Returns until when it may still wait.
    async fn wind_down(&self) -> Instant {
        self.leaving.token().cancelled().await;
        let gives_up = Instant::now() + LEAVE_WAIT;
        let _ = timeout_at(gives_up, self.outbox.drained()).await;
        gives_up
    }

    /// The host waits for this client no more, and asks somebody else.
    async fn detach(&self, gives_up: Instant) {
        let subscription = self.subscription().clone();
        match timeout_at(gives_up, self.host.detach(&subscription)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => debug!(%error, "could not detach from a session"),
            Err(_) => debug!("the host was out of reach as the tab left"),
        }
    }
}

impl SessionPort for RemotePort {
    fn post(
        &self,
        key: CommandKey,
        command: Command,
        _local: Option<LocalWork>,
    ) -> BoxFuture<'static, Acked> {
        if let Command::HoldWakes { on } = command {
            self.holds_wakes.store(on, Ordering::Release);
        }
        let rewind = matches!(command, Command::Rewind { .. }).then(|| command.clone());
        let ack = self.outbox.post(key.clone(), command);
        let outbox = Arc::clone(&self.outbox);
        Box::pin(async move {
            match ack.await {
                Err(lost) if may_have_acted(&lost) => match rewind {
                    Some(rewind) => ask_again(&outbox, key, rewind).await,
                    None => {
                        // Behind all the host told of it by then.
                        let _ = outbox.post(mint_key(), nothing()).await;
                        Err(lost)
                    }
                },
                // No file of this process keeps what a session that ended did not take, so
                // it is as lost as on the way there.
                Err(ended @ ApiError::Ended { .. }) => Err(refused(ended.to_string())),
                acked => acked,
            }
        })
    }

    fn leave(&self) -> Option<InputId> {
        self.leaving.handle().fire();
        None
    }

    fn resubscribe(&self, resume: ResumePoint) -> BoxFuture<'_, Result<Subscription, ApiError>> {
        Box::pin(async move {
            loop {
                let rebind = Some(self.subscription().clone());
                let request = request(&self.session, Some(resume.clone()), rebind);
                let error = match self.host.subscribe(request).await {
                    Ok(subscription) => {
                        self.subscribed(&subscription);
                        return Ok(subscription);
                    }
                    Err(error) => error,
                };
                if self.is_over(&error) {
                    self.outbox.close(refused(error.to_string()));
                    return Err(error);
                }
                warn!(%error, "could not subscribe again");
                sleep(RETRY_AFTER).await;
            }
        })
    }
}
