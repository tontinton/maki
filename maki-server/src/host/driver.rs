//! One session's driver: it owns the runtime, projects the agent's events,
//! folds them into the log and answers the host's requests. It is the only
//! writer of the session's view, queue and asks.

use std::collections::HashMap;
use std::future::{Future, pending};
use std::mem;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use maki_agent::headless::{Canceller, SessionInput};
use maki_agent::session::SessionTrack;
use maki_agent::{
    AgentEvent, AgentInput, AgentMode, Envelope, InputId, InputSource, RunLedger, RunTotals,
    SessionControl, SessionDefaults, SessionEndReason, SubagentInfo,
};
use maki_protocol::{
    ApiError, Ask, AskAnswer, AskId, AskKinds, AskResolver, Attendance, CancelTarget, Command,
    CommandAck, CommandKey, CommittedMessage, ConfigChange, Cursor, CursorSide, EndReason,
    ImageMediaType, MessageId, Mode, Origin, PermissionAnswer, PermissionAsk, ProjectAnswers,
    PromptInput, QueueItem, QueueItemId, QueuedWork, RejectCode, RunCause, RunRecord,
    SessionConfig, SessionEvent, SessionId, SessionTotals, Subscriber, Subscription,
    SubscriptionId, ToolCallId, ToolInfo, feature,
};
use maki_providers::model::Model;
use maki_providers::{ImageSource, Message};
use maki_storage::paths;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;
use tracing::warn;

use super::acks::{Acks, digest};
use super::log::Log;
use super::{
    LiveSummary, Registration, Request, ended, mint, not_subscribed, rejected, unknown, unsupported,
};
use crate::asks::{AskKind, AskRouter, RaisedQuestion, Route, Waiter, file_context, route};
use crate::projection::{self, Child, Input, Projected, Projection, subagent_end};
use crate::runtime::{RuntimeEvents, SessionRuntime};

const ITEM_NOT_QUEUED: &str = "the item already left the queue";
const UNKNOWN_MESSAGE: &str = "the cursor names no message this session committed";
const CUT_AT_A_CALL: &str = "the cursor cuts between a tool call and its result";
const NO_CONFIG: &str = "the session announced no config";
const NEVER_STARTED: &str = "the session ended before this work started";

/// What a driver starts from, besides its runtime.
pub(super) struct Opening {
    pub(super) session: SessionId,
    pub(super) cwd: PathBuf,
    pub(super) model: String,
    pub(super) defaults: SessionDefaults,
    pub(super) history: Vec<Message>,
    pub(super) title: Option<String>,
    /// What the session spent before this host opened it.
    pub(super) settled: SessionTotals,
    /// Trust is fixed for the frame (decision 10), so this is too.
    pub(super) project_answers: ProjectAnswers,
}

type Track = Pin<Box<dyn Future<Output = Option<SessionTrack>> + Send>>;

enum Lifecycle {
    Running(Box<SessionRuntime>),
    /// The runtime went to `finish`. `stop` cuts its wait for background
    /// work short, and is spent once sent.
    Finishing {
        track: Track,
        stop: Option<oneshot::Sender<SessionEndReason>>,
    },
    Finished,
}

/// Work the host handed the idle agent, whose run has not started yet.
/// There is one at most, since the host hands work only to an idle agent.
///
/// Its run opens on the agent's own `RunStarted`, not at the hand-over: the
/// agent may run something else first (a compaction a plugin asked for),
/// and that run must keep its own cause.
struct Dispatch {
    /// What the run that answers it names in its `RunOrigin`.
    input: InputId,
    cause: RunCause,
    /// The sender of its item.
    by: Option<SubscriptionId>,
}

impl Dispatch {
    /// Whether the root agent's `event` starts this work's run, or ends the
    /// work before its run could start: an error while no root run is open.
    fn opened_by(&self, event: &AgentEvent, root_running: bool) -> bool {
        match event {
            AgentEvent::RunStarted { origin } => origin.input() == Some(self.input),
            AgentEvent::Error { .. } => !root_running,
            _ => false,
        }
    }
}

pub(super) struct Driver {
    session: SessionId,
    cwd: PathBuf,
    home: Option<PathBuf>,
    log: Log,
    projection: Projection<fn() -> String>,
    lifecycle: Lifecycle,
    events: RuntimeEvents,
    events_ended: bool,
    /// The runtime's, so a run that wakes while it finishes still cancels.
    canceller: Canceller,
    spend: Arc<RunLedger>,
    settled: SessionTotals,
    defaults: SessionDefaults,
    project_answers: ProjectAnswers,
    router: AskRouter,
    raised: UnboundedReceiver<RaisedQuestion>,
    requests: UnboundedReceiver<Request>,
    requests_ended: bool,
    registration: Registration,
    acks: Acks,
    dispatched: Option<Dispatch>,
    /// Subagents whose end the host has not projected yet.
    subagents: HashMap<String, Arc<SessionControl>>,
    input_ended: bool,
    end_reason: Option<EndReason>,
    closers: Vec<oneshot::Sender<SessionTotals>>,
}

struct PermissionRequest {
    id: String,
    tool: String,
    scopes: Vec<String>,
    reason: Option<String>,
}

impl Driver {
    pub(super) fn new(
        opening: Opening,
        runtime: SessionRuntime,
        events: RuntimeEvents,
        raised: UnboundedReceiver<RaisedQuestion>,
        requests: UnboundedReceiver<Request>,
        registration: Registration,
    ) -> Self {
        let Opening {
            session,
            cwd,
            model,
            defaults,
            history,
            title,
            settled,
            project_answers,
        } = opening;
        let mut log = Log::new();
        let tools = runtime
            .tool_names()
            .iter()
            .map(|name| ToolInfo { name: name.clone() })
            .collect();
        log.publish(None, None, SessionEvent::Tools { tools });
        let config = SessionConfig {
            model,
            mode: Mode::Build,
            thinking: defaults.thinking.map(|thinking| thinking.to_string()),
            fast: defaults.fast,
            yolo: runtime.permissions().is_yolo(),
            workflow: defaults.workflow,
            context_window: None,
        };
        log.publish(None, None, SessionEvent::Config { config });
        if !history.is_empty() {
            let messages = history
                .into_iter()
                .map(|message| CommittedMessage {
                    id: MessageId(mint()),
                    message,
                })
                .collect();
            let reset = SessionEvent::HistoryReset {
                keep_through: None,
                messages,
            };
            log.publish(None, None, reset);
        }
        if let Some(title) = title {
            log.publish(None, None, SessionEvent::Title { title });
        }
        Self {
            session,
            cwd,
            home: paths::home(),
            log,
            projection: Projection::new(mint as fn() -> String, settled.clone()),
            router: AskRouter::new(runtime.answer_tx().clone()),
            canceller: runtime.canceller(),
            spend: Arc::clone(runtime.spend()),
            lifecycle: Lifecycle::Running(Box::new(runtime)),
            events,
            events_ended: false,
            settled,
            defaults,
            project_answers,
            raised,
            requests,
            requests_ended: false,
            registration,
            acks: Acks::default(),
            dispatched: None,
            subagents: HashMap::new(),
            input_ended: false,
            end_reason: None,
            closers: Vec::new(),
        }
    }

    /// The select is biased, and its order is the point. The agent's events
    /// come first, so a question or a command meets the state they led to,
    /// and a question whose call already ended is seen as ended. A dropped
    /// stream is let go before any request, so no command or ask is routed
    /// to a subscriber that left. The end comes last, once the session said
    /// everything.
    pub(super) async fn run(mut self) {
        while !(self.events_ended && matches!(self.lifecycle, Lifecycle::Finished)) {
            tokio::select! {
                biased;
                envelope = self.events.next(), if !self.events_ended => match envelope {
                    Some(envelope) => self.on_envelope(envelope).await,
                    None => {
                        self.events_ended = true;
                        self.fail_unstarted();
                        self.begin_finishing();
                    }
                },
                Some(raised) = self.raised.recv() => self.on_question(raised),
                () = self.log.dropped() => self.let_go_if_dropped(),
                request = self.requests.recv(), if !self.requests_ended => match request {
                    Some(request) => self.on_request(request),
                    None => {
                        self.requests_ended = true;
                        self.stop(SessionEndReason::Shutdown, EndReason::Shutdown);
                    }
                },
                // Dropping the track writes the full bill, now that nothing
                // spends any more.
                _track = finished(&mut self.lifecycle) => self.lifecycle = Lifecycle::Finished,
            }
        }
        self.finalize();
    }

    fn finalize(mut self) {
        let mut totals = self.settled;
        projection::add(&mut totals, &projection::spent(self.spend.totals()));
        // Nobody ended it, so it was stopped from outside.
        let reason = self.end_reason.unwrap_or(EndReason::Shutdown);
        let subscription = self.log.attached.as_ref().map(|attached| &attached.id);
        self.registration.ended(&self.session, subscription);
        let end = SessionEvent::SessionEnded {
            reason,
            failure: None,
            totals: totals.clone(),
        };
        self.log.publish(None, None, end);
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

    async fn on_envelope(&mut self, envelope: Envelope) {
        let Envelope {
            event, subagent, ..
        } = envelope;
        let permission = match &event {
            AgentEvent::PermissionRequest {
                id,
                tool,
                scopes,
                reason,
            } => Some(PermissionRequest {
                id: id.clone(),
                tool: tool.to_string(),
                scopes: scopes.clone(),
                reason: reason.clone(),
            }),
            _ => None,
        };
        if let Some(info) = &subagent
            && !self.subagents.contains_key(&info.parent_tool_use_id)
        {
            self.subagents
                .insert(info.parent_tool_use_id.clone(), Arc::clone(&info.control));
        }
        if subagent.is_none() {
            let running = self.root_running();
            if let Some(dispatch) = self
                .dispatched
                .take_if(|dispatch| dispatch.opened_by(&event, running))
            {
                self.start(dispatch);
                if matches!(event, AgentEvent::RunStarted { .. }) {
                    return;
                }
            }
        }
        let child = subagent.as_ref().map(|info| Child {
            info,
            started_at: epoch_ms(info.control.opened()),
        });
        let projected = self.projection.project(Input::Agent {
            event,
            subagent: child,
        });
        self.publish_projected(projected, None);
        if let Some(permission) = permission {
            self.ask_permission(permission, subagent.as_ref()).await;
        }
        self.end_subagents();
    }

    /// Opens the run of dispatched work, as its sender's.
    fn start(&mut self, dispatch: Dispatch) {
        let projected = self.projection.project(Input::Started {
            cause: dispatch.cause,
        });
        self.publish_projected(projected, dispatch.by.as_ref());
    }

    /// Work the agent stopped before starting still gets its one run.
    fn fail_unstarted(&mut self) {
        let Some(dispatch) = self.dispatched.take() else {
            return;
        };
        self.start(dispatch);
        let projected = self.projection.project(Input::Agent {
            event: AgentEvent::Error {
                message: NEVER_STARTED.into(),
                auth: false,
                totals: RunTotals::default(),
            },
            subagent: None,
        });
        self.publish_projected(projected, None);
    }

    fn publish_projected(&mut self, projected: Vec<Projected>, by: Option<&SubscriptionId>) {
        for Projected { origin, event } in projected {
            match event {
                SessionEvent::RunEnded { .. } => {
                    let withdrawn = self.router.withdraw_thread(origin.as_ref());
                    let root = origin.is_none();
                    self.log.publish(origin, by.cloned(), event);
                    self.publish_withdrawn(withdrawn);
                    if root {
                        self.dispatch();
                        self.end_if_drained();
                    }
                }
                SessionEvent::ToolCall { .. } => {
                    self.log.publish(origin, by.cloned(), event);
                    let withdrawn = self.router.withdraw_settled(&self.log.view);
                    self.publish_withdrawn(withdrawn);
                }
                _ => self.log.publish(origin, by.cloned(), event),
            }
        }
    }

    fn publish_withdrawn(&mut self, asks: Vec<(AskId, Option<Origin>)>) {
        for (id, origin) in asks {
            let resolved = SessionEvent::AskResolved {
                id,
                by: AskResolver::Withdrawn,
            };
            self.log.publish(origin, None, resolved);
        }
    }

    /// The agent never says when a subagent's session ended. Its control
    /// does.
    fn end_subagents(&mut self) {
        let ended: Vec<_> = self
            .subagents
            .iter()
            .filter_map(|(key, control)| subagent_end(control).map(|end| (key.clone(), end)))
            .collect();
        for (key, end) in ended {
            self.subagents.remove(&key);
            let projected = self.projection.project(Input::SubagentEnded {
                parent_tool_call: &key,
                end,
            });
            self.publish_projected(projected, None);
        }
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

    /// Hands the oldest queued item to the agent once it answered every
    /// input before, so a run's cause names exactly the items it runs.
    fn dispatch(&mut self) {
        let idle = self.runtime().is_some_and(SessionRuntime::idle);
        if !idle
            || self.dispatched.is_some()
            || self.root_running()
            || self.log.view.queue.is_empty()
        {
            return;
        }
        let mut items = self.log.view.queue.clone();
        let QueueItem { id, by, work } = items.remove(0);
        let (input, cause) = match work {
            QueuedWork::Prompt {
                input,
                mode,
                workflow,
            } => (
                SessionInput::Prompt(self.agent_input(input, &mode, workflow)),
                RunCause::Prompt { items: vec![id] },
            ),
            QueuedWork::Compact { instructions } => (
                SessionInput::Compact(instructions),
                RunCause::Compact { item: id },
            ),
            // Only this host queues, and it queues nothing it cannot run.
            QueuedWork::Unknown(raw) => {
                warn!(%raw, item = %id, "dropping queued work this host cannot run");
                self.log.publish(None, None, SessionEvent::Queue { items });
                return;
            }
        };
        let Some(Ok(sent)) = self.runtime().map(|runtime| runtime.send(input)) else {
            return;
        };
        self.log.publish(None, None, SessionEvent::Queue { items });
        self.dispatched = Some(Dispatch {
            input: sent,
            cause,
            by,
        });
    }

    fn agent_input(&self, input: PromptInput, mode: &Mode, workflow: bool) -> AgentInput {
        let images = input
            .images
            .into_iter()
            .filter_map(|image| ImageSource::try_from(image).ok())
            .collect();
        AgentInput::from_defaults(
            input.text,
            agent_mode(mode).unwrap_or_default(),
            images,
            SessionDefaults {
                workflow,
                ..self.defaults
            },
            InputSource::Headless,
        )
    }

    fn end_if_drained(&mut self) {
        if self.input_ended
            && self.dispatched.is_none()
            && self.log.view.queue.is_empty()
            && !self.root_running()
        {
            self.end_reason.get_or_insert(EndReason::Completed);
            self.begin_finishing();
        }
    }

    /// Hands the runtime to `finish`, which ends its input and waits for its
    /// background work per its `BackgroundMode`, unless a stop comes first.
    fn begin_finishing(&mut self) {
        self.lifecycle = match mem::replace(&mut self.lifecycle, Lifecycle::Finished) {
            Lifecycle::Running(runtime) => {
                let (stop, stopped) = oneshot::channel();
                let track = runtime.finish(async move {
                    match stopped.await {
                        Ok(reason) => reason,
                        Err(_) => pending().await,
                    }
                });
                Lifecycle::Finishing {
                    track: Box::pin(track),
                    stop: Some(stop),
                }
            }
            other => other,
        };
    }

    /// An explicit end names the reason, even over an input that ended.
    fn stop(&mut self, plugins: SessionEndReason, reason: EndReason) {
        self.end_reason = Some(reason);
        self.begin_finishing();
        if let Lifecycle::Finishing { stop, .. } = &mut self.lifecycle
            && let Some(stop) = stop.take()
        {
            let _ = stop.send(plugins);
        }
    }

    fn on_request(&mut self, request: Request) {
        match request {
            Request::Subscribe {
                subscriber,
                rebind,
                reply,
            } => {
                let _ = reply.send(self.subscribe(subscriber, rebind));
            }
            Request::Command {
                by,
                key,
                command,
                reply,
            } => {
                let _ = reply.send(self.command(by, key, command));
            }
            Request::Detach {
                subscription,
                reply,
            } => {
                let _ = reply.send(self.detach(&subscription));
            }
            Request::Close {
                plugins,
                reason,
                reply,
            } => {
                self.closers.push(reply);
                self.stop(plugins, reason);
            }
            Request::Summary { reply } => {
                let _ = reply.send(LiveSummary {
                    title: self.log.view.title.clone(),
                    state: self.log.view.state(),
                    needs_input: !self.log.view.asks.is_empty() && self.renderer().is_none(),
                });
            }
            Request::Cut { at, reply } => {
                let _ = reply.send(self.cut(&at));
            }
        }
    }

    /// A stream that dropped since the select last looked is let go first,
    /// so its id never lingers in the registry.
    fn subscribe(
        &mut self,
        subscriber: Subscriber,
        rebind: Option<SubscriptionId>,
    ) -> Result<Subscription, ApiError> {
        self.let_go_if_dropped();
        let subscription = self.log.attach(subscriber, rebind)?;
        self.registration
            .subscribed(&self.session, &subscription.id);
        Ok(subscription)
    }

    /// Its asks reroute at once per `unattended_asks`, which denies them
    /// until WP10 adds waiting.
    fn detach(&mut self, subscription: &SubscriptionId) -> Result<(), ApiError> {
        if !self.log.detach(subscription) {
            return Err(not_subscribed(subscription));
        }
        self.registration.unsubscribed(subscription);
        let unanswered = self.router.unanswer_all();
        self.publish_withdrawn(unanswered);
        Ok(())
    }

    /// No grace period yet (WP10), so a dropped stream detaches.
    fn let_go_if_dropped(&mut self) {
        let dropped = self
            .log
            .attached
            .as_ref()
            .filter(|attached| !attached.live())
            .map(|attached| attached.id.clone());
        if let Some(subscription) = dropped {
            let _ = self.detach(&subscription);
        }
    }

    fn command(
        &mut self,
        by: SubscriptionId,
        key: CommandKey,
        command: Command,
    ) -> Result<CommandAck, ApiError> {
        if self
            .log
            .attached
            .as_ref()
            .is_none_or(|attached| attached.id != by)
        {
            return Err(not_subscribed(&by));
        }
        let sent = digest(&command);
        if let Some(resent) = self.acks.resend(&key, sent) {
            return resent;
        }
        let ack = self.act(&by, &key, command)?;
        self.acks.keep(key, sent, ack.clone());
        Ok(ack)
    }

    fn act(
        &mut self,
        by: &SubscriptionId,
        key: &CommandKey,
        command: Command,
    ) -> Result<CommandAck, ApiError> {
        match command {
            Command::Prompt { input } => {
                if let Some(raw) = input
                    .images
                    .iter()
                    .find_map(|image| match &image.media_type {
                        ImageMediaType::Unknown(raw) => Some(raw),
                        _ => None,
                    })
                {
                    return Err(unknown(None, raw));
                }
                let (mode, workflow) = self
                    .log
                    .view
                    .config
                    .as_ref()
                    .map_or((Mode::Build, self.defaults.workflow), |config| {
                        (config.mode.clone(), config.workflow)
                    });
                let work = QueuedWork::Prompt {
                    input,
                    mode,
                    workflow,
                };
                self.enqueue(by, key, work)
            }
            Command::Compact { instructions } => {
                self.enqueue(by, key, QueuedWork::Compact { instructions })
            }
            Command::QueueRemove { item } => {
                if !self.unqueue(&item, by) {
                    return Err(rejected(RejectCode::ItemNotQueued, ITEM_NOT_QUEUED));
                }
                Ok(CommandAck::Accepted)
            }
            Command::QueueMove { item, to } => self.requeue(&item, to, by),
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
                    by: AskResolver::Answered,
                };
                self.log.publish(origin, Some(by.clone()), resolved);
                Ok(CommandAck::Accepted)
            }
            Command::Config { change } => self.configure(change, by),
            Command::SetDraft { text } => {
                self.log
                    .publish(None, Some(by.clone()), SessionEvent::Draft { text });
                Ok(CommandAck::Accepted)
            }
            Command::Steer { .. } => Err(unsupported(feature::STEER)),
            Command::Rewind { .. } => Err(unsupported(feature::REWIND)),
            Command::Background { .. } => Err(unsupported(feature::BACKGROUND)),
            Command::TaskStop { .. } => Err(unsupported(feature::TASK_STOP)),
            Command::SubagentSend { .. } => Err(unsupported(feature::SUBAGENT_SEND)),
            Command::Btw { .. } => Err(unsupported(feature::BTW)),
            Command::Shell { .. } => Err(unsupported(feature::SHELL)),
            Command::Reload => Err(unsupported(feature::RELOAD)),
            Command::McpToggle { .. } => Err(unsupported(feature::MCP_TOGGLE)),
            Command::Ui { .. } => Err(unsupported(feature::UI)),
            Command::Unknown(raw) => Err(unknown(None, &raw)),
        }
    }

    /// The item is the command's key (decision 15).
    fn enqueue(
        &mut self,
        by: &SubscriptionId,
        key: &CommandKey,
        work: QueuedWork,
    ) -> Result<CommandAck, ApiError> {
        if self.input_ended || self.runtime().is_none() {
            return Err(ended(&self.session));
        }
        let id = QueueItemId(key.0.clone());
        let mut items = self.log.view.queue.clone();
        items.push(QueueItem {
            id: id.clone(),
            by: Some(by.clone()),
            work,
        });
        self.log
            .publish(None, Some(by.clone()), SessionEvent::Queue { items });
        self.dispatch();
        Ok(CommandAck::Queued { item: id })
    }

    fn unqueue(&mut self, item: &QueueItemId, by: &SubscriptionId) -> bool {
        let mut items = self.log.view.queue.clone();
        let before = items.len();
        items.retain(|queued| queued.id != *item);
        if items.len() == before {
            return false;
        }
        self.log
            .publish(None, Some(by.clone()), SessionEvent::Queue { items });
        self.end_if_drained();
        true
    }

    fn requeue(
        &mut self,
        item: &QueueItemId,
        to: u32,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let mut items = self.log.view.queue.clone();
        let from = items
            .iter()
            .position(|queued| queued.id == *item)
            .ok_or_else(|| rejected(RejectCode::ItemNotQueued, ITEM_NOT_QUEUED))?;
        let moved = items.remove(from);
        let to = usize::try_from(to).map_or(items.len(), |to| to.min(items.len()));
        items.insert(to, moved);
        self.log
            .publish(None, Some(by.clone()), SessionEvent::Queue { items });
        Ok(CommandAck::Accepted)
    }

    /// `All` stops the work in flight and empties the queue.
    fn cancel(
        &mut self,
        target: CancelTarget,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        match target {
            CancelTarget::Run { run } => {
                if self.open_root_run().is_some_and(|record| record.run == run) {
                    self.canceller.cancel();
                }
            }
            CancelTarget::Item { item } => {
                if self.holds(&item) {
                    self.canceller.cancel();
                } else {
                    self.unqueue(&item, by);
                }
            }
            CancelTarget::All => {
                if self.root_running() || self.dispatched.is_some() {
                    self.canceller.cancel();
                }
                if !self.log.view.queue.is_empty() {
                    let emptied = SessionEvent::Queue { items: Vec::new() };
                    self.log.publish(None, Some(by.clone()), emptied);
                    self.end_if_drained();
                }
            }
            CancelTarget::Subagent { .. } => return Err(unsupported(feature::CANCEL_SUBAGENT)),
            CancelTarget::Tool { .. } => return Err(unsupported(feature::CANCEL_TOOL)),
            CancelTarget::Btw { .. } => return Err(unsupported(feature::CANCEL_BTW)),
            CancelTarget::Unknown(raw) => return Err(unknown(Some(feature::CANCEL), &raw)),
        }
        Ok(CommandAck::Accepted)
    }

    /// Whether the agent holds `item`: handed over, and its run not ended.
    fn holds(&self, item: &QueueItemId) -> bool {
        self.dispatched
            .as_ref()
            .map(|dispatch| &dispatch.cause)
            .into_iter()
            .chain(self.open_root_run().map(|record| &record.cause))
            .any(|cause| runs(cause, item))
    }

    fn configure(
        &mut self,
        change: ConfigChange,
        by: &SubscriptionId,
    ) -> Result<CommandAck, ApiError> {
        let runtime = self.runtime().ok_or_else(|| ended(&self.session))?;
        let mut config = self
            .log
            .view
            .config
            .clone()
            .ok_or_else(|| ApiError::Internal {
                message: NO_CONFIG.into(),
            })?;
        match change {
            ConfigChange::Model { model } => {
                let switched = Model::from_spec(&model)
                    .map_err(|e| rejected(RejectCode::UnknownModel, &format!("{model}: {e}")))?;
                runtime
                    .switch_model(switched)
                    .map_err(|_| ended(&self.session))?;
                config.model = model;
            }
            ConfigChange::Mode { mode } => {
                runtime.switch_mode(agent_mode(&mode)?);
                config.mode = mode;
            }
            // A session toggle, like `/yolo`, never `--yolo` or a saved rule.
            ConfigChange::Yolo { on } => {
                runtime.permissions().set_session_yolo(Some(on));
                config.yolo = on;
            }
            ConfigChange::Thinking { .. } => return Err(unsupported(feature::CONFIG_THINKING)),
            ConfigChange::Fast { .. } => return Err(unsupported(feature::CONFIG_FAST)),
            ConfigChange::Workflow { .. } => return Err(unsupported(feature::CONFIG_WORKFLOW)),
            ConfigChange::ContextWindow { .. } => {
                return Err(unsupported(feature::CONFIG_CONTEXT_WINDOW));
            }
            ConfigChange::Unknown(raw) => return Err(unknown(Some(feature::CONFIG), &raw)),
        }
        self.log
            .publish(None, Some(by.clone()), SessionEvent::Config { config });
        Ok(CommandAck::Accepted)
    }

    /// How many messages a fork at `at` keeps. A cut never splits a tool
    /// call from its result.
    fn cut(&self, at: &Cursor) -> Result<usize, ApiError> {
        let transcript = &self.log.view.root.transcript;
        let index = transcript
            .iter()
            .position(|committed| committed.id == at.message)
            .ok_or_else(|| rejected(RejectCode::CursorNotCuttable, UNKNOWN_MESSAGE))?;
        let keep = match &at.side {
            CursorSide::Before => index,
            CursorSide::After => index + 1,
            CursorSide::Unknown(raw) => return Err(unknown(None, raw)),
        };
        if keep > 0 && transcript[keep - 1].message.has_tool_calls() {
            return Err(rejected(RejectCode::CursorNotCuttable, CUT_AT_A_CALL));
        }
        Ok(keep)
    }

    /// The attendance of the open run's sender, read from the fold. `None`
    /// for a run no subscriber started, or one whose sender left.
    fn starter(&self) -> Option<&Attendance> {
        let by = self.open_root_run()?.by.as_ref()?;
        self.log
            .live_subscriber()
            .filter(|attached| attached.id == *by)
            .map(|attached| &attached.subscriber.attendance)
    }

    fn renderer(&self) -> Option<&AskKinds> {
        self.log
            .live_subscriber()
            .map(|attached| &attached.subscriber.asks)
    }

    /// An answer decided here raises no event, since nobody had to see it.
    async fn ask_permission(
        &mut self,
        request: PermissionRequest,
        subagent: Option<&SubagentInfo>,
    ) {
        let Some(waiter) = self.router.permission_waiter(&request.id, subagent) else {
            return;
        };
        match route(AskKind::Permission, self.starter(), self.renderer()) {
            Route::AllowOnce => waiter.settle(AskAnswer::Permission {
                answer: PermissionAnswer::AllowOnce,
            }),
            Route::Unanswered => waiter.unanswered(),
            Route::Forward => {
                let origin = subagent
                    .and_then(|info| self.projection.origin(&info.parent_tool_use_id))
                    .cloned();
                let call = ToolCallId(request.id);
                let raw_input = self
                    .log
                    .view
                    .thread(origin.as_ref())
                    .and_then(|thread| thread.calls.get(&call))
                    .and_then(|state| state.call.raw_input.clone())
                    .unwrap_or_default();
                let file_context =
                    file_context(&request.tool, &raw_input, &self.cwd, self.home.as_deref()).await;
                let ask = Ask::Permission(Box::new(PermissionAsk {
                    tool_call: call.clone(),
                    tool: request.tool,
                    raw_input,
                    scopes: request.scopes,
                    reason: request.reason,
                    origin: origin.clone(),
                    file_context,
                    project_answers: self.project_answers.clone(),
                }));
                let id = AskId(mint());
                self.router
                    .park(id.clone(), origin.clone(), Some(call), waiter);
                self.log
                    .publish(origin, None, SessionEvent::Ask { id, ask });
            }
        }
    }

    fn on_question(&mut self, raised: RaisedQuestion) {
        let RaisedQuestion {
            questions,
            call,
            reply,
        } = raised;
        // Its call was cancelled before the question got here.
        if reply.is_closed() {
            return;
        }
        let waiter = Waiter::Question(reply);
        match route(AskKind::Question, self.starter(), self.renderer()) {
            Route::Forward => {
                let id = AskId(mint());
                self.router.park(id.clone(), None, call, waiter);
                let ask = Ask::Question { questions };
                self.log.publish(None, None, SessionEvent::Ask { id, ask });
            }
            Route::AllowOnce | Route::Unanswered => waiter.unanswered(),
        }
    }
}

async fn finished(lifecycle: &mut Lifecycle) -> Option<SessionTrack> {
    match lifecycle {
        Lifecycle::Finishing { track, .. } => track.await,
        _ => pending().await,
    }
}

/// Whether a run of `cause` runs `item`.
fn runs(cause: &RunCause, item: &QueueItemId) -> bool {
    match cause {
        RunCause::Prompt { items } => items.contains(item),
        RunCause::Compact { item: compacted } => compacted == item,
        RunCause::Wake | RunCause::Unknown(_) => false,
    }
}

fn agent_mode(mode: &Mode) -> Result<AgentMode, ApiError> {
    match mode {
        Mode::Build => Ok(AgentMode::Build),
        Mode::Plan { path } => Ok(AgentMode::Plan(path.clone())),
        Mode::Unknown(raw) => Err(unknown(Some(feature::CONFIG_MODE), raw)),
    }
}

/// `at` by the host's wall clock.
fn epoch_ms(at: Instant) -> u64 {
    let now = SystemTime::now();
    let then = now.checked_sub(at.elapsed()).unwrap_or(now);
    then.duration_since(UNIX_EPOCH).map_or(0, |since| {
        u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
    })
}

#[cfg(test)]
mod tests {
    use maki_agent::RunOrigin;
    use test_case::test_case;

    use super::*;

    const INPUT: InputId = 3;

    fn started(origin: RunOrigin) -> AgentEvent {
        AgentEvent::RunStarted { origin }
    }

    fn prompted(input: InputId) -> AgentEvent {
        started(RunOrigin::Prompt {
            input,
            text: String::new(),
        })
    }

    fn failed() -> AgentEvent {
        AgentEvent::Error {
            message: NEVER_STARTED.into(),
            auth: false,
            totals: RunTotals::default(),
        }
    }

    #[test_case(prompted(INPUT), false, true ; "its_own_run_starts_it")]
    #[test_case(started(RunOrigin::Compact { input: INPUT }), false, true ; "its_compaction_starts_it")]
    #[test_case(prompted(INPUT + 1), false, false ; "another_inputs_run_does_not")]
    #[test_case(started(RunOrigin::Requested), false, false ; "a_plugin_compaction_does_not")]
    #[test_case(failed(), false, true ; "an_error_before_any_run_ends_it")]
    #[test_case(failed(), true, false ; "an_error_in_another_run_does_not")]
    fn dispatched_work_opens_only_its_own_run(event: AgentEvent, root_running: bool, opens: bool) {
        let dispatch = Dispatch {
            input: INPUT,
            cause: RunCause::Prompt { items: Vec::new() },
            by: None,
        };
        assert_eq!(dispatch.opened_by(&event, root_running), opens);
    }
}
