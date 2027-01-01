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
use maki_agent::agent::retitle_live;
use maki_agent::headless::Canceller;
use maki_agent::{
    AgentInput, AgentMode, Cutter, Delivery, EndReason as ControlEnd, InputSource, ModelSlot,
    SessionDefaults, SessionEndReason, SessionSpend, chat_options,
};
use maki_lua::UiAction;
use maki_protocol::{
    ApiError, AskKinds, AskResolver, BtwId, CancelTarget, ClientKind, Command, CommandAck,
    CommandInfo, CommandKey, DropReason, EndReason, MessageId, ProjectAnswers, PromptInput,
    QueuedWork, RejectCode, ResumePoint, RunRecord, SessionEvent, SessionId, SessionTotals,
    SessionView, ShellId, Subscriber, Subscription, SubscriptionId, ToolCallId, UiAnswer, UiAsk,
    UiCallId, UiEvent, feature,
};
use maki_providers::model::Model;
use maki_providers::{ImageSource, Message};
use maki_storage::sessions::{StoredWriters, normalize_title};
use maki_storage::{StateDir, now_millis};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::{oneshot, watch};
use tokio::time;
use unicode_segmentation::UnicodeSegmentation;

use self::events::{is_piece, tell_spend};
use self::plan::Plan;
use self::queue::InHand;
use self::wake::due;
use super::acks::{Acks, Reply};
use super::btws::{About, Btws};
use super::hosted::Request;
use super::inboxes::Inboxes;
use super::lists::Lists;
use super::log::{Client, EventLog};
use super::moves::Moves;
use super::news::News;
use super::paths::Found;
use super::place::Place;
use super::rows::{self, Rows};
use super::rules::{Rules, Work};
use super::shell::Shells;
use super::ui::Windows;
use super::{
    Registration, Transcript, ended, looked_up, mint, not_subscribed, rejected, session_ref,
    unsupported,
};
use crate::asks::{AskRouter, RaisedQuestion};
use crate::clock::until;
use crate::lua::LuaHost;
use crate::persist::Recorder;
use crate::projection::{self, Projected, Projection, changed_inboxes};
use crate::runtime::{RuntimeEvents, SessionRuntime};
use crate::services::commands::SessionCommands;
use crate::services::quota::{Asked, Quotas};
#[cfg(any(test, feature = "testing"))]
use crate::testing::sessions::Gate;

mod asks;
mod events;
mod live;
mod open;
mod plan;
mod plugins;
mod queue;
mod settings;
mod wake;

const CALL_NOT_RUNNING: &str = "no call of the session runs under this id";
const SUBAGENT_NOT_RUNNING: &str = "no subagent of the session runs under this id";
const TASK_RUNNING: &str = "the task still runs";
const TASK_NOT_RUNNING: &str = "no task of the session runs under this id";
/// A title is drawn on one row, wherever it goes.
const MAX_TITLE_BYTES: usize = 256;
const BLANK_TITLE: &str = "a title needs something to show";
/// How long a session that ends waits for its last write. A network disk or a
/// busy one can take many seconds and still work. A process that ends hosts has
/// to give them at least this.
pub const WRITER_DRAIN: Duration = Duration::from_secs(30);

/// What a stored session spent before this open, as it recorded it.
pub(super) struct Carried {
    /// Without what `pricing` is still at.
    pub(super) totals: SessionTotals,
    /// `provider/model` it recorded.
    pub(super) model: String,
    /// The context it last filled, so a client shows it before the next turn.
    pub(super) context_size: Option<u32>,
    pub(super) pricing: Option<PendingCost>,
}

/// Costs by model that the open did not wait for. One no provider serves any
/// more is left out: its cost stays unknown rather than priced at another
/// model's rates.
pub(super) type PendingCost = Pin<Box<dyn Future<Output = Vec<(String, f64)>> + Send>>;

/// The carried spend, still being priced.
struct Pricing {
    model: String,
    cost: PendingCost,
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

/// What a command names, resolved by the host before the command got here.
pub(super) struct Resolved {
    /// Of a `ConfigChange::Model`.
    pub(super) model: Option<Model>,
    /// The driver goes by this one and never by the client's spelling.
    pub(super) path: Option<Found>,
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

    /// Hands `input` to the inbox of the running subagent `child`, read at
    /// its next turn boundary under the subagent's own settings, the way a
    /// message typed in its tab always went. A subagent that ended, or was
    /// never announced, is not running.
    fn send_to_subagent(
        &mut self,
        key: &CommandKey,
        child: &SessionId,
        input: PromptInput,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let not_running = || rejected(RejectCode::NotRunning, SUBAGENT_NOT_RUNNING);
        let (control, opts) = self
            .log
            .view
            .subagents
            .get(child)
            .filter(|subagent| subagent.ended.is_none())
            .and_then(|subagent| self.inboxes.get(&subagent.origin.parent_tool_call.0))
            .ok_or_else(not_running)?;
        let PromptInput { text, images } = input;
        let images = images.into_iter().map(ImageSource::from).collect();
        let defaults = SessionDefaults {
            workflow: false,
            ..self.defaults()
        };
        let mut message = AgentInput::from_defaults(
            text,
            AgentMode::Build,
            images,
            defaults,
            source(&self.log, Some(by)),
        );
        if let Some(opts) = opts {
            message.thinking = opts.thinking;
            message.fast = opts.fast;
        }
        control
            .send_as(key.0.clone(), message, Delivery::NextTurn)
            .map_err(|reason| rejected(RejectCode::NotRunning, &reason.to_string()))?;
        self.tell_inboxes();
        Ok(CommandAck::Accepted)
    }

    /// Asked after each step, since nothing says that a plugin put a message in.
    fn tell_inboxes(&mut self) {
        let inbox_of = |call: &str| self.inboxes.get(call).map(|(control, _)| control);
        for Projected { origin, event } in changed_inboxes(&self.log.view, inbox_of) {
            self.log.publish(origin, None, event);
        }
    }

    /// Ends the subagent `call` opened, as stopped by the user. The runtime's
    /// own stops only cancel, which reads as a turn cut from above, and the
    /// parent would be told how to resume what the user just stopped. `false`
    /// when it had ended.
    fn end_subagent(&self, call: &str) -> bool {
        self.inboxes
            .get(call)
            .is_some_and(|(control, _)| control.end(ControlEnd::Stopped(Cutter::User)))
    }

    /// Each change replaces the whole list, so an unchanged one says nothing.
    fn publish_commands(&mut self) {
        let commands = offered(&self.commands, self.ui.as_ref());
        if commands != self.log.view.commands {
            self.log
                .publish(None, None, SessionEvent::Commands { commands });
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

    /// A command waits for its ack where the driver cannot give it at once.
    pub(super) fn on_command(
        &mut self,
        by: SubscriptionId,
        key: CommandKey,
        command: Command,
        found: Resolved,
        reply: Reply,
    ) {
        let sent_as = key.clone();
        let acked = match self.log.client(&by).is_some() || by.is_plugins() {
            true => self.command(by, key, command, found).transpose(),
            false => Some(Err(not_subscribed(&by))),
        };
        if let Some(acked) = acked {
            let _ = reply.send(acked);
        } else if let Some(reply) = self.acks.wait(&sent_as, reply) {
            self.draft_acks.wait(&sent_as, reply);
        }
    }

    /// What a plugin shows in the session, see [`route`].
    ///
    /// [`route`]: super::asked::route
    pub(super) fn show(&mut self, action: UiAction) {
        if let Some(ui) = &mut self.ui {
            ui.show(action, &mut self.log, &mut self.draft_acks);
        }
    }

    /// What a plugin wants of a client. Without an answer nobody does it.
    pub(super) fn ask_client(
        &mut self,
        to: Option<SubscriptionId>,
        ask: UiAsk,
        reply: oneshot::Sender<(UiCallId, UiAnswer)>,
    ) {
        if let Some(ui) = &mut self.ui {
            ui.ask(to, ask, reply, &mut self.log, &mut self.draft_acks);
        }
    }

    /// The text a client edited is in its file, or why it is not.
    pub(super) fn call_over(&mut self, call: UiCallId, failed: Option<String>) {
        let over = SessionEvent::Ui(UiEvent::CallOver { call, failed });
        self.log.publish(None, None, over);
    }

    /// Somebody opens the live session and has yet to attach, so it does not end for being
    /// left. Answered with `false` by one that is on its way out.
    pub(super) fn stay(&mut self, reply: oneshot::Sender<bool>) {
        let stays = !self.is_leaving();
        self.is_left &= !stays;
        let _ = reply.send(stays);
    }

    pub(super) fn close(
        &mut self,
        plugins: SessionEndReason,
        reason: EndReason,
        reply: oneshot::Sender<SessionTotals>,
    ) {
        self.closers.push(reply);
        self.stop(plugins, reason);
    }

    pub(super) fn subscribe(
        &mut self,
        subscriber: Subscriber,
        resume: Option<ResumePoint>,
        rebind: Option<SubscriptionId>,
        reply: oneshot::Sender<Subscription>,
    ) {
        let rebinding = rebind.clone();
        // One that answers none, like the daemon as it looks at a session, has no user.
        let has_user = subscriber.asks != AskKinds::default();
        let subscription = self.log.attach(subscriber, resume, rebind);
        self.is_left = false;
        self.registration
            .subscribed(&self.session, &subscription.id);
        self.reattend();
        if has_user {
            for text in self.notices.take().into_iter().flatten() {
                self.log.publish(None, None, SessionEvent::Notice { text });
            }
        }
        if let Err(unclaimed) = reply.send(subscription)
            && rebinding.as_ref() != Some(&unclaimed.id)
        {
            // Nobody got this new subscription, so it must not attend asks for a whole
            // grace. A rebind whose reply was lost keeps its grace, like any lost stream.
            let _ = self.detach(&unclaimed.id);
        }
    }

    /// Final: its asks reroute at once per `unattended_asks`, and its items
    /// still run.
    pub(super) fn detach(&mut self, subscription: &SubscriptionId) -> Result<(), ApiError> {
        if !self.log.detach(subscription) {
            return Err(not_subscribed(subscription));
        }
        self.unsubscribed(subscription);
        self.reattend();
        Ok(())
    }

    fn unsubscribed(&mut self, subscription: &SubscriptionId) {
        self.is_left = self.ends_left && self.log.clients().is_empty();
        self.registration.unsubscribed(subscription);
        if let Some(ui) = &mut self.ui {
            ui.left(subscription, &mut self.log, &mut self.draft_acks);
        }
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

    /// A resend gets its first ack, whatever the disk says of its path by now.
    /// `None` leaves the ack to [`Acks::done`].
    fn command(
        &mut self,
        by: SubscriptionId,
        key: CommandKey,
        command: Command,
        found: Resolved,
    ) -> Result<Option<CommandAck>, ApiError> {
        // A hold ends with its subscription, so one sent again under a new one
        // has to hold again.
        if matches!(command, Command::HoldWakes { .. }) {
            return self.act(&by, &key, command, found).map(Some);
        }
        for acks in [&self.acks, &self.draft_acks] {
            if let Some(resent) = acks.resend(&key) {
                return Ok(Some(resent));
            }
            if acks.is_pending(&key) {
                return Ok(None);
            }
        }
        let is_frequent = matches!(
            command,
            Command::SetDraft { .. } | Command::DrawCall { .. } | Command::Ui(_)
        );
        let ack = self.take(by, &key, command, found)?;
        let acks = match is_frequent {
            true => &mut self.draft_acks,
            false => &mut self.acks,
        };
        match &ack {
            Some(ack) => acks.keep(key, ack.clone()),
            None => acks.begin(key),
        }
        Ok(ack)
    }

    /// `None` when [`Moves`], [`Rules`], [`Plan`] or [`Windows`] say later how it went.
    fn take(
        &mut self,
        by: SubscriptionId,
        key: &CommandKey,
        command: Command,
        found: Resolved,
    ) -> Result<Option<CommandAck>, ApiError> {
        if let Some(work) = Work::of(&command) {
            self.rules.start(work, key.clone(), by);
            return Ok(None);
        }
        if let Command::Background { call } = &command
            && let Some(lua) = &self.lua
        {
            let chat = session_ref(&self.session)?.id();
            let ask = |call: &ToolCallId| lua.move_call(chat, call);
            let view = &self.log.view;
            self.moves.start(view, key.clone(), by, call.clone(), ask)?;
            return Ok(None);
        }
        if let Command::Plan { act } = &command
            && self.reads_plan_for(act, key, &by)
        {
            return Ok(None);
        }
        let command = match (command, &mut self.ui) {
            (Command::Ui(input), Some(ui)) => {
                return ui.command(&by, key, input, &mut self.log, &mut self.draft_acks);
            }
            (command, _) => command,
        };
        self.act(&by, key, command, found).map(Some)
    }

    fn act(
        &mut self,
        by: &SubscriptionId,
        key: &CommandKey,
        command: Command,
        Resolved { model, path }: Resolved,
    ) -> Result<CommandAck, ApiError> {
        match command {
            Command::Prompt { input } => {
                let work = self.prompt_work(input)?;
                self.enqueue(by, key, work)
            }
            Command::Compact { instructions } => {
                let work = QueuedWork::Compact { instructions };
                self.enqueue(by, key, work)
            }
            Command::QueueRemove { item } => {
                match self.inboxes.take_back(&item.0) {
                    true => self.tell_inboxes(),
                    false => self.unqueue(item, DropReason::Removed, by)?,
                }
                Ok(CommandAck::Accepted)
            }
            Command::EndInput => {
                self.input_ended = true;
                self.end_if_drained();
                Ok(CommandAck::Accepted)
            }
            Command::Cancel { target } => self.cancel(target, by),
            Command::Answer { ask, answer } => {
                let origin = self.router.answer(&ask, answer)?;
                let resolved = SessionEvent::AskResolved {
                    id: ask,
                    resolver: AskResolver::Answered,
                };
                self.log.publish(origin, Some(by.clone()), resolved);
                self.dispatch();
                Ok(CommandAck::Accepted)
            }
            Command::Config { change } => self.configure(change, model, path, by),
            Command::SetDraft { text, writers } => self.set_draft(text, writers, by),
            Command::SetTitle { title } => self.set_title(&title, by),
            Command::SetCwd { .. } => self.set_cwd(path, by),
            Command::Plan { act } => self.act_on_plan(&act, by),
            Command::Rewind { to } => self.rewind(&to, by),
            Command::DrawCall { call, child, click } => {
                let asked = rows::Asked { call, child, click };
                let session = session_ref(&self.session)?;
                self.rows
                    .ask(asked, session, &self.log.view, &self.recorder);
                Ok(CommandAck::Accepted)
            }
            Command::Background { .. } => Err(unsupported(feature::BACKGROUND)),
            Command::TaskStop { call } => self.stop_task(&call),
            Command::TaskForget { call, part } => self.forget_task(call, part, by),
            Command::HoldWakes { on } => {
                self.log.hold_wakes(by, on);
                Ok(CommandAck::Accepted)
            }
            Command::SubagentSend { child, input } => self.send_to_subagent(key, &child, input, by),
            Command::Btw { id, question } => self.ask_btw(id, question, by),
            Command::Shell {
                command,
                hide_from_model,
            } => self.run_shell(key, command, hide_from_model, by),
            Command::ReadQuota => self.read_quota(by),
            Command::ReadModels => {
                self.lists.look_for_models();
                Ok(CommandAck::Accepted)
            }
            Command::ReadPermissionRules => Err(unsupported(feature::READ_PERMISSION_RULES)),
            Command::RemovePermissionRule { rule } => {
                self.rules.remove_own(&rule, by, &mut self.log)
            }
            Command::McpToggle { server, enabled } => self.lists.toggle(server, enabled),
            Command::Ui(_) => Err(unsupported(feature::UI)),
        }
    }

    /// `All` stops the work in flight and drops every queued item. With no run open it
    /// stops the one a result is about to start as well, which has no name yet. No run
    /// holds a side question or a command of the user, so those go on.
    fn cancel(
        &mut self,
        target: CancelTarget,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        match target {
            CancelTarget::Run { run } => {
                if self.open_root_run().is_some_and(|record| record.run == run) {
                    self.cut_run();
                }
            }
            CancelTarget::Item { item } => {
                if !self.cut_if_taken(&item, DropReason::Cancelled)
                    && self
                        .unqueue(item.clone(), DropReason::Cancelled, by)
                        .is_err()
                    && self.holds(&item)
                {
                    self.cut_run();
                }
            }
            CancelTarget::All => {
                if self.root_running() || self.hand.dispatched.is_some() {
                    self.cut_run();
                }
                if !self.root_running() {
                    self.drop_due();
                }
                self.drop_queue(DropReason::Cancelled, Some(by));
                self.end_if_drained();
            }
            CancelTarget::Subagent { child } => {
                let not_running = || rejected(RejectCode::NotRunning, SUBAGENT_NOT_RUNNING);
                let call = self
                    .log
                    .view
                    .subagents
                    .get(&child)
                    .filter(|subagent| subagent.ended.is_none())
                    .map(|subagent| subagent.origin.parent_tool_call.0.clone())
                    .ok_or_else(not_running)?;
                let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
                let ended = self.end_subagent(&call);
                if !runtime.cancel_subagent(&call) && !ended {
                    return Err(not_running());
                }
            }
            CancelTarget::Tool { call } => {
                let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
                if !runtime.cancel_call(&call.0) {
                    return Err(rejected(RejectCode::NotRunning, CALL_NOT_RUNNING));
                }
            }
            CancelTarget::Btw { id } => return self.btws.cancel(id, by, &mut self.log),
            CancelTarget::Shell { id } => return self.shells.cancel(&id, by),
        }
        Ok(CommandAck::Accepted)
    }

    /// What `/tasks` does to the task of `call`. The plugins' registry has all
    /// that runs in the background, a moved call of a subagent too, also while
    /// the session only waits for that work. Any other task is a subagent of the
    /// open run.
    fn stop_task(&self, call: &ToolCallId) -> Result<CommandAck, ApiError> {
        let lua = self
            .lua
            .as_ref()
            .ok_or_else(|| unsupported(feature::TASK_STOP))?;
        let plugin = lua.stop_task(session_ref(&self.session)?.id(), call);
        if plugin.is_none() {
            if !self.end_subagent(&call.0) {
                return Err(rejected(RejectCode::NotRunning, TASK_NOT_RUNNING));
            }
            if let Some(runtime) = self.runtime() {
                runtime.cancel_subagent(&call.0);
            }
        }
        lua.task_stopped(&self.session, call, plugin.as_deref());
        Ok(CommandAck::Accepted)
    }

    /// A session on its way to the disk for the last time takes nothing any more,
    /// so no client is told of what is not stored.
    fn takes_changes(&self) -> Result<(), ApiError> {
        match self.lifecycle {
            Lifecycle::Saving(_) | Lifecycle::Saved => Err(ended(&self.session)),
            _ => Ok(()),
        }
    }

    /// Tells every client what `by` set.
    fn set(&mut self, event: SessionEvent, by: &SubscriptionId) -> Result<CommandAck, ApiError> {
        self.takes_changes()?;
        self.log.publish(None, Some(by.clone()), event);
        Ok(CommandAck::Accepted)
    }

    /// Whoever says one saw all of the box, also what waited in there as the host opened the
    /// session.
    fn set_draft(
        &mut self,
        text: String,
        writers: Option<StoredWriters>,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        self.takes_changes()?;
        self.recorder.let_go_of_held();
        self.set(SessionEvent::Draft { text, writers }, by)
    }

    fn set_title(&mut self, title: &str, by: &SubscriptionId) -> Result<CommandAck, ApiError> {
        self.takes_changes()?;
        let title = stored_title(title).map_err(|why| rejected(RejectCode::InvalidValue, why))?;
        self.recorder.set_title(title.clone());
        if let Ok(session) = session_ref(&self.session) {
            retitle_live(session.id(), title.clone());
        }
        self.set(SessionEvent::Title { title }, by)
    }

    /// The process stays where it is, and so does the root of the session's
    /// permissions, or a client could give the agent a folder by moving there.
    fn set_cwd(&mut self, cwd: Option<Found>, by: &SubscriptionId) -> Result<CommandAck, ApiError> {
        let usage_cwd = self
            .usage_cwd
            .as_ref()
            .ok_or_else(|| unsupported(feature::SET_CWD))?;
        self.takes_changes()?;
        let cwd = looked_up(cwd)?;
        let stored = cwd.to_string_lossy().into_owned();
        usage_cwd.store(Arc::new(stored.clone()));
        self.recorder.set_cwd(stored);
        self.cwd.clone_from(&cwd);
        self.place = Place::at(&cwd);
        let set = self.set(SessionEvent::Cwd { cwd }, by);
        self.place.tell(&mut self.log);
        set
    }

    /// A task of an earlier process is only in the recorder. One nobody knows, or
    /// that is forgotten already, is as gone as the sender wants it.
    fn forget_task(
        &mut self,
        call: ToolCallId,
        part: Option<String>,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        self.takes_changes()?;
        let view = &self.log.view;
        if view.runs_task(&call, part.as_deref()) {
            return Err(rejected(RejectCode::StillRunning, TASK_RUNNING));
        }
        let is_told = view.is_forgotten(&call, part.as_deref());
        let mut is_known = has_task(view, &call, part.as_deref());
        if part.is_none() {
            is_known |= self.recorder.forget(&call.0);
            self.projection.forget(&call.0);
        }
        if is_told || !is_known {
            return Ok(CommandAck::Accepted);
        }
        if part.is_none() {
            self.recorder.mark_forgotten(&call.0);
        }
        self.set(SessionEvent::TaskForgotten { call, part }, by)
    }

    fn ask_btw(
        &mut self,
        id: BtwId,
        question: String,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
        let about = About {
            connection: runtime.connection(),
            session: runtime.session_ref().clone(),
            opts: chat_options(&self.defaults()),
        };
        self.btws.start(id, question, about, by, &mut self.log)
    }

    /// Runs `command` as the user who runs the host, and asks nobody. It is input
    /// like a prompt, and only a client's `Command::Shell` gets here: no text of a
    /// prompt, a plugin or the model is read as one. A key the session knows is a
    /// resend, so it runs once.
    fn run_shell(
        &mut self,
        key: &CommandKey,
        command: String,
        hide_from_model: bool,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let id = ShellId(key.0.clone());
        if self.shells.knows(&self.log.view, &id) {
            return Ok(CommandAck::Accepted);
        }
        if self.input_ended || self.runtime().is_none() {
            return Err(ended(&self.session));
        }
        let cwd = self.cwd.clone();
        self.shells
            .start(id, command, hide_from_model, cwd, by, &mut self.log)
    }

    /// The ack comes before any provider answered.
    fn read_quota(&mut self, by: &SubscriptionId) -> Result<CommandAck, ApiError> {
        let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
        let slot = runtime.connection().borrow().clone();
        let stored = self.recorder.session();
        let billed = stored
            .iter()
            .flat_map(|stored| stored.usage_by_spec().keys());
        let config = self.log.view.config.as_ref();
        let asked = Asked {
            model: config.map(|config| config.model.as_str()),
            slot,
            billed: billed.map(String::as_str).collect(),
            live: self.registration.live(),
        };
        if let Some(providers) = self.quotas.read(asked, by) {
            self.log
                .publish(None, Some(by.clone()), SessionEvent::Quota { providers });
        }
        Ok(CommandAck::Accepted)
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

/// What a client can type.
fn offered(commands: &SessionCommands, ui: Option<&Windows>) -> Vec<CommandInfo> {
    let hosted = commands.list();
    match ui {
        Some(ui) => ui.beside(hosted),
        None => hosted,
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

/// `title` up to [`MAX_TITLE_BYTES`], cut between two characters as a reader
/// sees them, since half of a joined emoji is another one.
fn cut_to_row(title: &str) -> String {
    let ends = title.grapheme_indices(true).map(|(at, _)| at);
    let ends = ends.chain([title.len()]);
    let end = ends.take_while(|end| *end <= MAX_TITLE_BYTES).last();
    normalize_title(&title[..end.unwrap_or_default()])
}

/// A title somebody gives a session, as every session stores and shows it.
pub fn stored_title(title: &str) -> Result<String, &'static str> {
    let title = cut_to_row(&normalize_title(title));
    match title.is_empty() {
        true => Err(BLANK_TITLE),
        false => Ok(title),
    }
}

/// Whether the fold has the task, or the `part` of it.
fn has_task(view: &SessionView, call: &ToolCallId, part: Option<&str>) -> bool {
    let state = view.root.calls.get(call);
    match part {
        Some(part) => {
            state.is_some_and(|state| state.call.parts.iter().any(|listed| listed.id == part))
        }
        None => state.is_some() || view.tasks_of(call).next().is_some(),
    }
}

/// Where plugins read a prompt came from: the frontend that sent it. An
/// item whose sender left reads as headless, since nobody is there. One of a plugin
/// comes from a TUI if the session has one, as that is where the user sees it.
fn source(log: &EventLog, by: Option<&SubscriptionId>) -> InputSource {
    let is_tui = |client: &&Client| client.subscriber.client.kind == ClientKind::Tui;
    let client = by.and_then(|by| match by.is_plugins() {
        true => log.clients().iter().find(is_tui),
        false => log.client(by),
    });
    match client.map(|client| &client.subscriber.client.kind) {
        Some(ClientKind::Tui) => InputSource::Tui,
        Some(ClientKind::Acp) => InputSource::Acp,
        Some(ClientKind::Print | ClientKind::Sdk) | None => InputSource::Headless,
    }
}

#[cfg(test)]
mod tests {
    use maki_protocol::{
        AskKinds, ClientInfo, Seq, Sequenced, Subscriber, ToolCall, ToolPart, ToolStatus,
    };
    use test_case::test_case;

    use super::*;
    use crate::host::HostSettings;

    const ITEM: &str = "k-1";
    const SENDER: &str = "s-1";
    const CALL: &str = "toolu_batch";
    const PART: &str = "1";
    const DONE_PART: &str = "2";

    /// A handler that goes by it must not take the TUI for `-p`.
    #[test_case(Some(ClientKind::Tui), InputSource::Tui ; "in_front_of_a_tui")]
    #[test_case(Some(ClientKind::Sdk), InputSource::Headless ; "in_front_of_an_sdk")]
    #[test_case(None, InputSource::Headless ; "in_front_of_nobody")]
    fn a_prompt_of_a_plugin_comes_from_the_tui(kind: Option<ClientKind>, expected: InputSource) {
        let mut log = EventLog::new(&HostSettings::default());
        let _streams: Vec<_> = kind
            .into_iter()
            .map(|kind| {
                let client = ClientInfo {
                    name: SENDER.into(),
                    version: SENDER.into(),
                    kind,
                };
                let asks = AskKinds::default();
                log.attach(Subscriber { asks, client }, None, None)
            })
            .collect();
        let by = SubscriptionId::plugins();
        assert_eq!(source(&log, Some(&by)), expected);
    }

    /// A moved call with a part that is done and one that `ends` with it.
    fn batch(ends: bool) -> SessionView {
        let part = |id: &str, status: ToolStatus| ToolPart {
            id: id.into(),
            name: id.into(),
            tool: id.into(),
            status,
        };
        let status = match ends {
            true => ToolStatus::Done,
            false => ToolStatus::Running,
        };
        let call = ToolCall {
            id: ToolCallId(CALL.into()),
            tool: CALL.into(),
            status: ToolStatus::Done,
            summary: None,
            raw_input: None,
            annotation: None,
            allowed_by: None,
            written_path: None,
            backgrounded: !ends,
            parts: vec![part(DONE_PART, ToolStatus::Done), part(PART, status)],
            output: None,
            header: None,
            duration_ms: None,
            moved_at: Some(0),
            ended_at: None,
        };
        let mut view = SessionView::default();
        view.apply(&Sequenced {
            seq: Seq(1),
            origin: None,
            by: None,
            event: SessionEvent::ToolCall { call },
        });
        view
    }

    #[test_case(false, None, (true, true) ; "a_call_with_a_part_at_work")]
    #[test_case(false, Some(PART), (true, true) ; "the_part_at_work")]
    #[test_case(false, Some(DONE_PART), (false, true) ; "a_part_that_is_done_meanwhile")]
    #[test_case(false, Some(ITEM), (false, false) ; "a_part_it_never_had")]
    #[test_case(true, None, (false, true) ; "a_call_that_ended")]
    #[test_case(true, Some(PART), (false, true) ; "the_last_part_of_one_that_ended")]
    fn a_part_of_a_call_is_forgotten_by_itself(
        ends: bool,
        part: Option<&str>,
        expected: (bool, bool),
    ) {
        let (view, call) = (batch(ends), ToolCallId(CALL.into()));
        let asked = (view.runs_task(&call, part), has_task(&view, &call, part));
        assert_eq!(asked, expected);
    }
}
