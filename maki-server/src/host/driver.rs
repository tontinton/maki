//! One session's driver: it owns the runtime, projects the agent's events,
//! folds them into the log and answers the host's requests. It is the only
//! writer of the session's view, queue and asks.

use std::future::{Future, pending};
use std::mem;
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use arc_swap::ArcSwap;
use futures::FutureExt;
use futures::future::BoxFuture;
use maki_agent::headless::Canceller;
use maki_agent::{ModelSlot, SessionDefaults, SessionEndReason, SessionSpend};
use maki_protocol::{
    ApiError, AskResolver, DropReason, EndReason, MessageId, ProjectAnswers, RunRecord,
    SessionEvent, SessionId, SessionTotals,
};
use maki_providers::Message;
use maki_storage::{StateDir, now_millis};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::{oneshot, watch};
use tokio::time;

pub(super) use self::commands::Resolved;
pub use self::commands::stored_title;
use self::events::{is_piece, tell_spend};
use self::plan::Plan;
use self::queue::InHand;
use self::wake::due;
use super::acks::Acks;
use super::btws::Btws;
use super::hosted::Request;
use super::inboxes::Inboxes;
use super::lists::Lists;
use super::log::EventLog;
use super::moves::Moves;
use super::news::News;
use super::place::Place;
use super::rows::Rows;
use super::rules::Rules;
use super::shell::Shells;
use super::ui::Windows;
use super::{Registration, Transcript, ended, mint};
use crate::asks::{AskRouter, RaisedQuestion};
use crate::clock::until;
use crate::lua::LuaHost;
use crate::persist::Recorder;
use crate::projection::{self, Projected, Projection};
use crate::runtime::{RuntimeEvents, SessionRuntime};
use crate::services::commands::SessionCommands;
use crate::services::quota::Quotas;
#[cfg(any(test, feature = "testing"))]
use crate::testing::sessions::Gate;

mod asks;
mod clients;
mod commands;
mod events;
mod live;
mod open;
mod plan;
mod plugins;
mod queue;
mod settings;
mod wake;

/// How long a session that ends waits for its last write. A network disk or a
/// busy one can take many seconds and still work. A process that ends hosts has
/// to give them at least this.
pub const WRITER_DRAIN: Duration = Duration::from_secs(30);

/// What of the spend before this open had no price yet.
struct Pricing {
    /// `provider/model` the session recorded.
    model: String,
    /// By model, and not waited for by the open.
    cost: BoxFuture<'static, Vec<(String, f64)>>,
}

/// Ends with the panic of whatever it waited for.
type Finish = Pin<Box<dyn Future<Output = thread::Result<()>> + Send>>;

/// `Running`, `Finishing`, `Finished`, `Saving` and `Saved`, in that order. The
/// host serves requests all the way, so a close that comes late still gets its
/// answer.
enum Lifecycle {
    Running(Box<SessionRuntime>),
    /// The runtime went to `finish`. `stop` cuts its wait for background
    /// work short, and is spent once sent.
    Finishing {
        finish: Finish,
        stop: Option<oneshot::Sender<SessionEndReason>>,
    },
    /// The agent is gone. What it said last may still have to be heard.
    Finished,
    /// All of it was heard, and the last of it is on its way to the disk.
    Saving(Finish),
    Saved,
}

impl Lifecycle {
    /// What [`finished`] waited for is over.
    fn finish(&mut self) {
        *self = match self {
            Self::Saving(_) => Self::Saved,
            _ => Self::Finished,
        };
    }
}

pub(super) struct Driver {
    session: SessionId,
    cwd: PathBuf,
    /// Of `cwd`.
    place: Place,
    log: EventLog,
    /// Hears of asks nobody attends, and stops and moves the calls of plugins.
    lua: Option<LuaHost>,
    /// `None` when no client draws what plugins show.
    ui: Option<Windows>,
    news: News,
    projection: Projection<fn() -> String>,
    rows: Rows,
    lifecycle: Lifecycle,
    events: RuntimeEvents,
    events_ended: bool,
    /// The runtime's, so a run that wakes while it finishes still cancels.
    canceller: Canceller,
    spend: SessionSpend,
    settled: SessionTotals,
    pricing: Option<Pricing>,
    /// What the user has to hear about how the session opened, and what it said itself
    /// since, like that its model cannot be reached. The first client with a user gets them,
    /// since no catch-up tells of one. `None` once it did.
    notices: Option<Vec<String>>,
    /// What the config asks for, which gives each model its thinking level
    /// until somebody picks one.
    configured: SessionDefaults,
    /// Read once at open, like the TUI does at launch.
    commands: SessionCommands,
    lists: Lists,
    btws: Btws,
    moves: Moves,
    rules: Rules,
    shells: Shells,
    quotas: Quotas,
    plan: Plan,
    /// The runtime's, so the host takes back a model it could not connect.
    kept_model: watch::Receiver<String>,
    /// The runtime's, which plugins still read while the session ends.
    connection: watch::Receiver<Option<Arc<ModelSlot>>>,
    /// Where plan files start.
    storage: StateDir,
    /// The project the session's rounds are billed in, which moves with its
    /// folder. `None` for a session that stays in the folder it opened in.
    usage_cwd: Option<Arc<ArcSwap<String>>>,
    /// Trust is fixed for the frame (decision 10), so this is too.
    project_answers: ProjectAnswers,
    router: AskRouter,
    recorder: Recorder,
    /// What the user has to hear of the writes of the session.
    saves: UnboundedReceiver<String>,
    raised: UnboundedReceiver<RaisedQuestion>,
    requests: UnboundedReceiver<Request>,
    requests_ended: bool,
    registration: Registration,
    acks: Acks,
    /// The acks of drafts, of rows to draw and of what is typed for a plugin, which come with
    /// every keystroke and would push out those of prompts. Kept, as a draft that acts twice
    /// undoes what was typed since on another client.
    draft_acks: Acks,
    hand: InHand,
    /// `SubagentSend` finds one through the fold's `Origin`.
    inboxes: Inboxes,
    /// See [`BackgroundMode::Wake`].
    ///
    /// [`BackgroundMode::Wake`]: maki_protocol::BackgroundMode::Wake
    wakes: bool,
    input_ended: bool,
    /// See [`HostSettings::ends_left`].
    ends_left: bool,
    /// The last client left for good, and nobody opened the session since.
    is_left: bool,
    end_reason: Option<EndReason>,
    closers: Vec<oneshot::Sender<SessionTotals>>,
}

impl Driver {
    /// The select is biased, and its order is the point. The agent's events
    /// come first, so a question or a command meets the state they led to,
    /// and a question whose call already ended is seen as ended. A dropped
    /// stream starts its grace before any request is taken. Deadlines come
    /// after requests, so an answer that arrives with its `deny_after` still
    /// wins. A wake comes after requests too, so a prompt or a hold sent before
    /// it goes first. A live tool body comes after them all, so a chatty call
    /// can't starve them, and the rows of finished calls after that. The end comes last,
    /// once the session said everything.
    ///
    /// Each step ends in a checkpoint, but one that only streamed a piece of
    /// something, which stores nothing and comes by the thousand.
    ///
    /// A session whose agent panicked is stored like any other. Then its panic
    /// goes on, and nobody is told that the session ended well.
    pub(super) async fn run(mut self) {
        let mut panicked = None;
        #[cfg(any(test, feature = "testing"))]
        let mut gate = Gate::new();
        while !matches!(self.lifecycle, Lifecycle::Saved) {
            #[cfg(any(test, feature = "testing"))]
            gate.pass().await;
            let deadline = self.next_deadline();
            let mailbox = self.waking_mailbox();
            let untold = self.untold_mailbox();
            tokio::select! {
                biased;
                envelope = self.events.next(), if !self.events_ended => match envelope {
                    Some(envelope) => {
                        let streams = is_piece(&envelope.event);
                        self.on_envelope(envelope);
                        if streams {
                            continue;
                        }
                    }
                    None => {
                        self.events_ended = true;
                        self.recorder.ending();
                        self.give_back_wake();
                        let cut = self.projection.finish(now_millis());
                        self.publish_projected(cut, None);
                        self.fail_unstarted();
                        self.begin_finishing();
                    }
                },
                Some(raised) = self.raised.recv() => self.on_question(raised),
                Some(said) = self.btws.heard() => self.btws.hear(said, &mut self.log),
                said = self.shells.heard() => {
                    let is_end = said.is_end();
                    self.shells.hear(said, &mut self.log);
                    if !is_end {
                        continue;
                    }
                    self.offer_steering();
                    self.end_if_drained();
                }
                (providers, by) = self.quotas.heard() => {
                    self.log.publish(None, by, SessionEvent::Quota { providers });
                }
                read = self.plan.read() => self.on_plan_read(read),
                () = self.moves.answered() => {}
                Ok(()) = self.kept_model.changed() => self.on_model_kept(),
                () = self.log.dropped() => {}
                // A session on its way out shuts its servers down, which is no
                // news of theirs.
                () = self.lists.changed(), if matches!(self.lifecycle, Lifecycle::Running(_)) => {
                    self.lists.tell(&mut self.log);
                    // The prompts of a server come and go with it.
                    self.publish_commands();
                }
                () = self.place.changed() => self.place.tell(&mut self.log),
                Some(text) = self.saves.recv() => self.notice(text),
                heard = self.rules.heard() => self.rules.hear(heard, &mut self.log, &mut self.acks),
                cost = priced(self.pricing.as_mut()), if self.pricing.is_some() => self.on_priced(&cost),
                request = self.requests.recv(), if !self.requests_ended => match request {
                    Some(request) => request(&mut self),
                    None => {
                        self.requests_ended = true;
                        self.stop(SessionEndReason::Shutdown, EndReason::Shutdown);
                    }
                },
                () = due(mailbox.as_ref()), if mailbox.is_some() => self.start_wake(),
                // Told below, like every change of it.
                () = due(untold.as_ref()), if untold.is_some() => {}
                () = until(deadline) => self.on_deadline(),
                () = self.projection.changed() => {
                    let projected = self.projection.sample();
                    self.publish_projected(projected, None);
                }
                () = plugins_heard(self.ui.as_mut()), if self.ui.is_some() => {
                    if let Some(ui) = &mut self.ui {
                        ui.take_in(&mut self.log, &mut self.draft_acks);
                    }
                    // A window can need the user.
                    self.tell_plugins();
                    continue;
                }
                // The file has none of it, so there is nothing to checkpoint.
                Some(drawing) = self.rows.drawn(),
                    if matches!(self.lifecycle, Lifecycle::Running(_)) =>
                {
                    let news = self.rows.news(drawing, &self.log.view, &self.recorder);
                    if let Some(Projected { origin, event }) = news {
                        self.log.publish(origin, None, event);
                    }
                    continue;
                }
                finished = finished(&mut self.lifecycle) => {
                    panicked = panicked.or(finished.err());
                    self.lifecycle.finish();
                }
            }
            if !self.root_running() {
                self.tell_wakes();
            }
            self.tell_inboxes();
            self.offer_due_plan();
            self.moves.settle(&self.log.view, &mut self.acks);
            self.shells.settle(&self.log.view);
            let is_cutting = !self.hand.rewinds.is_empty();
            self.recorder.checkpoint(&self.log.view, is_cutting);
            if let Some(title) = self.recorder.untold_title(&self.log.view) {
                self.log.publish(None, None, SessionEvent::Title { title });
            }
            self.tell_plugins();
            self.end_if_left();
            // Every command ends before the session does.
            let is_over = self.events_ended && self.shells.is_idle();
            if is_over && matches!(self.lifecycle, Lifecycle::Finished) {
                self.lifecycle = Lifecycle::Saving(self.save_last());
            }
        }
        if let Some(panic) = panicked {
            resume_unwind(panic);
        }
        // The session is on disk by now, so a client told it ended finds it
        // there.
        self.finalize();
    }

    /// Stores what is left and lets go of the recorder, and so of the claim if
    /// nobody else has a clone. Then the session can open again as soon as it
    /// ended. What the disk does not take by [`WRITER_DRAIN`] stays with the writer,
    /// and the process names it if it ends without.
    fn save_last(&mut self) -> Finish {
        let recorder = mem::take(&mut self.recorder);
        recorder.finish(&self.log.view, self.root_running());
        tell_spend(&recorder, &mut self.log);
        let flushed = recorder.flush();
        Box::pin(async move {
            if let Some(flushed) = flushed {
                let _ = time::timeout(WRITER_DRAIN, flushed).await;
            }
            Ok(())
        })
    }

    fn finalize(mut self) {
        self.hand.steering.release();
        self.drop_queue(DropReason::SessionEnded, None);
        if let Some(ui) = &mut self.ui {
            ui.end(&mut self.log, &mut self.draft_acks);
        }
        let mut totals = self.settled;
        projection::add(&mut totals, &projection::spent(self.spend.totals()));
        // Nobody ended it, so it was stopped from outside.
        let reason = self.end_reason.unwrap_or(EndReason::Shutdown);
        let subscriptions = self.log.clients().iter().map(|client| &client.id);
        self.registration.ended(subscriptions);
        self.log.end(reason, totals.clone());
        for closer in self.closers {
            let _ = closer.send(totals.clone());
        }
    }

    fn runtime(&self) -> Option<&SessionRuntime> {
        match &self.lifecycle {
            Lifecycle::Running(runtime) => Some(runtime.as_ref()),
            _ => None,
        }
    }

    /// The carried spend's cost came in, so the root's totals grow by it, on
    /// a `Usage` that spent nothing under the message the last one named.
    /// The file gets the same. A cost nobody can price stays unknown.
    fn on_priced(&mut self, priced: &[(String, f64)]) {
        let cost = priced.iter().map(|(_, cost)| *cost).reduce(|a, b| a + b);
        let (Some(Pricing { model, .. }), Some(cost)) = (self.pricing.take(), cost) else {
            return;
        };
        self.recorder.price(priced);
        let priced = SessionTotals {
            cost: Some(cost),
            list_cost: Some(cost),
            ..SessionTotals::default()
        };
        projection::add(&mut self.settled, &priced);
        let totals = self.projection.settle(&priced).clone();
        let view = &self.log.view;
        let usage = SessionEvent::Usage {
            message: view
                .root
                .last_usage
                .clone()
                .unwrap_or_else(|| MessageId(mint())),
            model,
            turn: SessionTotals::default(),
            totals,
            context_size: view.context.as_ref().and_then(|context| context.size),
            context_window: view.context.as_ref().map_or(0, |context| context.window),
            stop_reason: None,
        };
        self.log.publish(None, None, usage);
        tell_spend(&self.recorder, &mut self.log);
    }

    fn root_running(&self) -> bool {
        self.open_root_run().is_some()
    }

    fn open_root_run(&self) -> Option<&RunRecord> {
        self.log
            .view
            .root
            .runs
            .last()
            .filter(|record| record.ended.is_none())
    }

    fn end_if_drained(&mut self) {
        if self.input_ended
            && self.hand.dispatched.is_none()
            && self.log.view.queue.is_empty()
            && !self.root_running()
            && self.shells.is_idle()
        {
            self.end_reason.get_or_insert(EndReason::Completed);
            self.begin_finishing();
        }
    }

    /// Nobody needs a session any more that all left and that has no work.
    fn end_if_left(&mut self) {
        if self.is_left && self.runtime().is_some() && !self.is_busy() {
            self.stop(SessionEndReason::Reset, EndReason::Closed);
        }
    }

    /// Hands the runtime to `finish`, which ends its input and waits for its
    /// background work per its `BackgroundMode`, unless a stop comes first. The
    /// user's commands end with it.
    fn begin_finishing(&mut self) {
        self.give_back_wake();
        self.shells.cancel_all();
        self.lifecycle = match mem::replace(&mut self.lifecycle, Lifecycle::Finished) {
            Lifecycle::Running(runtime) => {
                let (stop, stopped) = oneshot::channel();
                let finish = runtime.finish(async move {
                    match stopped.await {
                        Ok(reason) => reason,
                        Err(_) => pending().await,
                    }
                });
                Lifecycle::Finishing {
                    finish: Box::pin(AssertUnwindSafe(finish).catch_unwind()),
                    stop: Some(stop),
                }
            }
            other => other,
        };
    }

    /// An explicit end names the reason, even over an input that ended. The run it cuts
    /// may have taken a prompt and said nothing of it yet, which then waits on.
    fn stop(&mut self, plugins: SessionEndReason, reason: EndReason) {
        self.recorder.ending();
        self.end_reason = Some(reason);
        self.begin_finishing();
        if let Lifecycle::Finishing { stop, .. } = &mut self.lifecycle
            && let Some(stop) = stop.take()
        {
            let _ = stop.send(plugins);
        }
    }

    /// Whether nothing stops the end of the session any more. One whose input ended still
    /// takes clients until its background work is done.
    fn is_leaving(&self) -> bool {
        match &self.lifecycle {
            Lifecycle::Running(_) => false,
            Lifecycle::Finishing { stop, .. } => stop.is_none(),
            Lifecycle::Finished | Lifecycle::Saving(_) | Lifecycle::Saved => true,
        }
    }

    /// Also for the first client with a user, if none was here yet.
    fn notice(&mut self, text: String) {
        if let Some(held) = &mut self.notices {
            held.push(text.clone());
        }
        self.log.publish(None, None, SessionEvent::Notice { text });
    }

    fn next_deadline(&self) -> Option<time::Instant> {
        self.log
            .next_expiry()
            .into_iter()
            .chain(self.router.next_deadline())
            .chain(self.recorder.deadline())
            .min()
    }

    /// Subscriptions whose grace ran out leave first, so the asks they
    /// attended start their own wait.
    fn on_deadline(&mut self) {
        let expired = self.log.expire();
        for subscription in &expired {
            self.unsubscribed(subscription);
        }
        if !expired.is_empty() {
            self.reattend();
        }
        let denied = self.router.expire();
        self.publish_resolved(denied, AskResolver::Timeout);
        self.dispatch();
    }

    /// A session on its way to the disk for the last time takes nothing any more,
    /// so no client is told of what is not stored.
    fn takes_changes(&self) -> Result<(), ApiError> {
        match self.lifecycle {
            Lifecycle::Saving(_) | Lifecycle::Saved => Err(ended(&self.session)),
            _ => Ok(()),
        }
    }

    /// The root history as clients were told it, and the model the session
    /// runs on. A committed message carries its id, see [`projection::named`].
    pub(super) fn transcript(&self) -> Transcript {
        let messages = self
            .log
            .view
            .root
            .transcript
            .iter()
            .map(|committed| Message::clone(&committed.message))
            .collect();
        let model = self
            .log
            .view
            .config
            .as_ref()
            .map(|config| config.model.clone())
            .unwrap_or_default();
        Transcript {
            messages,
            cwd: self.cwd.clone(),
            context_size: self
                .log
                .view
                .context
                .as_ref()
                .and_then(|context| context.size)
                .unwrap_or_default(),
            model,
            kept: self.recorder.session(),
        }
    }
}

async fn plugins_heard(ui: Option<&mut Windows>) {
    match ui {
        Some(ui) => ui.heard().await,
        None => pending().await,
    }
}

async fn priced(pricing: Option<&mut Pricing>) -> Vec<(String, f64)> {
    match pricing {
        Some(pricing) => (&mut pricing.cost).await,
        None => pending().await,
    }
}

async fn finished(lifecycle: &mut Lifecycle) -> thread::Result<()> {
    match lifecycle {
        Lifecycle::Finishing { finish, .. } | Lifecycle::Saving(finish) => finish.await,
        _ => pending().await,
    }
}
