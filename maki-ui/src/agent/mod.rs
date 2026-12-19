mod host;
mod settings;
pub(crate) mod shared_queue;

use std::env;
use std::mem;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use maki_agent::agent::publish_live_history;
use maki_agent::headless::{Connector, PromptSlots};
use maki_agent::permissions::PermissionManager;
use maki_agent::prompt::ResolvedPrompts;
use maki_agent::session::Resumed;
use maki_agent::{
    CancelToken, CancelTrigger, Envelope, History, HistorySnapshot, SessionMailbox, SharedMessages,
};
#[cfg(test)]
use maki_agent::{McpConfigErrors, McpSnapshotReader};
use maki_lua::EventHandle;
use maki_protocol::{
    AskKinds, Attendance, ClientInfo, ClientKind, ConfigChange, SessionConfig, Subscriber,
    UiSupport,
};
use maki_providers::provider::BoxFuture;
use maki_providers::{ContextGauge, Message, Model};
use maki_server::persist::HostFacts;
use maki_server::{AttachRequest, Attached, AttachingHost};
use maki_storage::id::SessionRef;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_util::task::AbortOnDropHandle;
use tracing::{info, warn};

use crate::app::App;

pub(crate) use self::host::HostUpdate;
use self::host::{TabHost, TabStream};
pub(crate) use self::shared_queue::{QueuedMessage, TabQueue};

const CLIENT_NAME: &str = "maki";
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Why a tab's agent loop is replaced.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Respawn {
    /// The tab's own session moved on (rewind, `/new`). Its meta lags behind
    /// the mailbox then, so the receipts it lists are not lost work.
    Restart,
    /// A stored session was loaded into the tab. The receipts it left
    /// unanswered come back as lost notices, ahead of its restored queue.
    Load,
}

/// What every session a tab spawns shares. The host owns the stack they
/// run on, so a respawn hands these on as they are.
#[derive(Clone)]
pub(crate) struct AgentDeps {
    /// Only the WP2 harness reads these back to build its app.
    #[cfg(test)]
    pub(crate) mcp_config_errors: McpConfigErrors,
    pub(crate) host: Arc<AttachingHost>,
    /// What the tab's sessions connect their models through, `None` for the
    /// providers the process registered.
    pub(crate) connector: Option<Arc<dyn Connector>>,
}

/// What a tab starts its session on: the settings it shows, which the host
/// takes over from there.
pub(crate) struct TabStart {
    /// As the catalog has it, before the session's cap.
    pub(crate) model: Model,
    pub(crate) config: SessionConfig,
    pub(crate) permissions: Arc<PermissionManager>,
}

impl TabStart {
    pub(crate) fn of(app: &App) -> Self {
        Self {
            model: app.state.catalog_model().clone(),
            config: app.session_config(),
            permissions: Arc::clone(&app.permissions),
        }
    }
}

/// The tab's session on the host. What the tab asks of it (`queue`) goes
/// out per session, so an old one can never take new input. The output
/// channels are per-tab: `respawn` reuses them, so anyone still holding a
/// sender (a Lua restore reply, a click, a call an old runtime moved to the
/// background) can always deliver. Stale events are filtered by `run_id`,
/// not by killing the channel.
pub(crate) struct AgentHandles {
    pub(crate) agent_rx: UnboundedReceiver<Envelope>,
    pub(crate) agent_tx: UnboundedSender<Envelope>,
    /// What the runtimes say, which the serving host passes on to `agent_tx`.
    stream: TabStream,
    /// What the host tells the tab besides the runtimes' events: settings
    /// another client changed, and the answers to its side questions.
    pub(crate) host_rx: UnboundedReceiver<HostUpdate>,
    /// Where the main chat answers its asks. A permission's answer reaches
    /// the host as a command, see [`TabHost`], and the rest reach the agent
    /// until every ask is a command.
    pub(crate) answer_tx: UnboundedSender<String>,
    pub(crate) history: SharedMessages,
    pub(crate) deps: AgentDeps,
    /// The tab's intents for the host: prompts, removals and Esc, which is
    /// a watermark on the tab's run ids, and its settings.
    pub(crate) queue: TabQueue,
    /// Ends the session, which Esc never does. Dropping it does too.
    teardown: CancelTrigger,
    mailbox: SessionMailbox,
    /// What the host knows about the session it serves, which the tab's
    /// keeper stamps over the tab's own view on every checkpoint.
    facts: Arc<HostFacts>,
    task: AbortOnDropHandle<()>,
}

impl AgentHandles {
    /// Only the tab's host task lives here, see [`AgentDeps`].
    pub(crate) fn open(
        start: TabStart,
        resumed: Resumed,
        lua_handle: EventHandle,
        deps: AgentDeps,
    ) -> Self {
        spawn_agent_internal(
            unbounded_channel(),
            TabStream::default(),
            start,
            resumed,
            lua_handle,
            deps,
            0,
        )
    }

    #[cfg(test)]
    pub(crate) fn mcp_reader(&self) -> McpSnapshotReader {
        self.deps.host.mcp_reader()
    }

    pub(crate) fn apply_to_app(&self, app: &mut App) {
        app.answer_tx = Some(self.answer_tx.clone());
        app.mailbox = Some(self.mailbox.clone());
        app.shared_history = Some(Arc::clone(&self.history));
        app.keeper.attach(Arc::clone(&self.facts));
        app.queue.set_shared(self.queue.clone());
        let restore_tx =
            maki_agent::EventSender::new(self.agent_tx.clone(), crate::app::RESTORE_RUN_ID);
        app.restore_event_tx = Some(restore_tx.clone());
        for chat in &mut app.chats {
            chat.set_restore_channel(Some(restore_tx.clone()));
        }
    }

    /// The host owns the session's settings. The event loop calls this on
    /// every pass and before anything goes out, so code that changes one in
    /// the tab never has to remember to tell the host, and only what changed
    /// goes out.
    pub(crate) fn sync_config(&self, app: &App) {
        self.queue.sync_config(app.session_config());
    }

    /// The tab shows the host's settings under its own changes the host has
    /// not shown yet, and the host announced new ones or refused a change.
    pub(crate) fn follow_config(&self, app: &mut App) {
        self.sync_config(app);
        let Some(shown) = self.queue.shown_config() else {
            return;
        };
        if shown != app.session_config() {
            app.adopt_config(&shown);
            self.queue.adopted_config(app.session_config());
        }
    }

    /// Connects the session's model again at its next run, which is how a
    /// login or new provider settings reach it.
    pub(crate) fn reconnect(&self, app: &App) {
        self.queue.configure(ConfigChange::Model {
            model: app.state.model.spec(),
        });
    }

    /// Esc: stops {run_id} and everything queued under it or before it. The
    /// session lives on and takes the next run.
    pub(crate) fn cancel_run(&self, run_id: u64) {
        self.queue.cancel_through(run_id);
    }

    pub(crate) fn cancel_subagent(&self, tool_use_id: String) {
        self.queue.cancel_subagent(tool_use_id);
    }

    /// Respawn or shutdown: this session is done, whatever it was in the
    /// middle of. What is still queued stays queued for the session file:
    /// once it is withdrawn the host hands nothing more to the session and
    /// the tab sends nothing more. The tab's checkpoints from here on are
    /// the host's to finish once the session ended, see
    /// [`HostFacts::settle`]: the host task ends only after that write.
    pub(crate) fn cancel_all(&self) {
        self.facts.withdraw_queue();
        self.teardown.handle().fire();
    }

    pub(crate) fn mailbox(&self) -> &SessionMailbox {
        &self.mailbox
    }

    /// Outlives the host task, so a shutdown reads what it finished with.
    pub(crate) fn facts(&self) -> Arc<HostFacts> {
        Arc::clone(&self.facts)
    }

    /// The new session runs on the app's settings, permissions and Lua
    /// handle.
    pub(crate) fn reopen(&mut self, history: Vec<Message>, app: &mut App, reason: Respawn) {
        // The output channel survives the respawn, so this bump is the only
        // thing that makes the old runtime's in-flight envelopes stale. It lives
        // here so no caller can respawn without it.
        app.run_id += 1;
        let resumed = Resumed {
            id: SessionRef::from(app.state.session.id),
            history,
            // A respawn carries the app's last reported count across, so
            // the next request is not left guessing at its own prompt.
            context_size: app.state.context_size,
            frame: app.state.session.frame().cloned(),
            session: None,
        };
        let new = spawn_agent_internal(
            (
                self.agent_tx.clone(),
                mem::replace(&mut self.agent_rx, unbounded_channel().1),
            ),
            self.stream.clone(),
            TabStart::of(app),
            resumed,
            app.lua_event_handle.clone(),
            self.deps.clone(),
            app.run_id,
        );
        let old = mem::replace(self, new);
        // Repoint the app at the new queue before the restored items go in,
        // so they land where the new host serves them.
        self.apply_to_app(app);
        // The first restored prompt can start a run at once, and that run
        // has to drain the lost notices with it.
        if reason == Respawn::Load {
            app.restore_lost_background();
        }
        app.flush_restored_queue();
        old.cancel_all();
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    /// Hand back the host task, dropping every channel so the runtime can
    /// wind down. The caller sends `CancelAll` first and then awaits all
    /// tabs at once via [`join_all`] instead of paying a serial timeout
    /// per tab.
    pub(crate) fn into_task(self) -> AbortOnDropHandle<()> {
        self.task
    }
}

/// Wait for every agent task under one shared timeout, not one per task. A
/// task that panicked was logged when it did, and the shutdown after this
/// still has to run, so it only ends its own wait.
pub(crate) async fn join_all(tasks: Vec<AbortOnDropHandle<()>>, timeout: Duration) {
    info!(
        count = tasks.len(),
        "waiting for agents to finish (timeout {timeout:?})"
    );
    let joined = tokio::time::timeout(timeout, async {
        for task in tasks {
            if let Err(error) = task.await {
                warn!(%error, "agent task failed");
            }
        }
    })
    .await;
    if joined.is_err() {
        warn!("agents did not finish within {timeout:?}, forcing shutdown");
    }
}

/// The tab's runtime, attached to the host, and the task that serves the
/// tab from it. The mirror and the mailbox are in place before this
/// returns, so a checkpoint never sees a session that is not there yet.
/// The old runtime's tail the stream relays, with run ids below
/// `runs_from`, is no measure of this one's transcript.
fn spawn_agent_internal(
    (agent_tx, agent_rx): (UnboundedSender<Envelope>, UnboundedReceiver<Envelope>),
    stream: TabStream,
    start: TabStart,
    resumed: Resumed,
    lua_handle: EventHandle,
    deps: AgentDeps,
    runs_from: u64,
) -> AgentHandles {
    let Resumed {
        id,
        history,
        context_size,
        frame,
        ..
    } = resumed;
    let TabStart {
        model,
        config,
        permissions,
    } = start;
    // Seeded empty because the history below publishes the real snapshot
    // synchronously, before any handle escapes: a checkpoint adopting the
    // empty one would wipe a resumed conversation from disk.
    let mirror: SharedMessages = Arc::new(ArcSwap::from_pointee(HistorySnapshot::default()));
    publish_live_history(id.id(), &mirror);
    let transcript = history.clone();
    let history = History::restored(history)
        .with_frame(frame)
        .with_mirror(Arc::clone(&mirror));
    let mailbox = SessionMailbox::register(id.id());
    let (teardown, stop) = CancelToken::new();
    let (runtime_answers, answers) = unbounded_channel();
    let (answer_tx, tab_answers) = unbounded_channel();
    let Attached {
        session,
        events,
        feed,
    } = deps.host.attach(AttachRequest {
        session: id.clone(),
        model,
        config: config.clone(),
        permissions,
        connector: deps.connector.clone(),
        mailbox: mailbox.clone(),
        history,
        transcript,
        gauge: ContextGauge::restored(context_size),
        events: stream.sender(),
        answer_tx: runtime_answers.clone(),
        answers,
        prompt_slots: lua_prompt_slots(lua_handle, id),
        runs_from,
        stop,
        cwd: env::current_dir().unwrap_or_default(),
        title: None,
        subscriber: tui_subscriber(),
    });
    let session = Arc::new(session);
    let (queue, queue_feed, posted) = shared_queue::queue(Some((Arc::clone(&session), config)));
    let facts = HostFacts::new(
        mailbox.clone(),
        queue_feed.steering(),
        context_size,
        runs_from,
    );
    stream.route(runs_from, feed, Arc::clone(&facts));
    let (updates, host_rx) = unbounded_channel();
    let host = TabHost::new(
        (stream.clone(), agent_tx.clone()),
        session,
        (tab_answers, runtime_answers),
        (Arc::clone(&facts), Arc::clone(&mirror)),
        (queue_feed, posted),
        runs_from,
        updates,
    );
    let task = AbortOnDropHandle::new(tokio::spawn(host.serve(events)));

    AgentHandles {
        agent_rx,
        agent_tx,
        stream,
        host_rx,
        answer_tx,
        history: mirror,
        deps,
        queue,
        teardown,
        mailbox,
        facts,
        task,
    }
}

/// The TUI attends every ask its runs raise, so none waits out
/// `unattended_asks` while the user is there to answer it.
fn tui_subscriber() -> Subscriber {
    Subscriber {
        attendance: Attendance::Interactive,
        asks: AskKinds {
            permission: true,
            question: true,
            ..AskKinds::default()
        },
        ui: UiSupport::default(),
        client: ClientInfo {
            name: CLIENT_NAME.into(),
            version: CLIENT_VERSION.into(),
            kind: ClientKind::Tui,
        },
    }
}

/// Plugins answer for the session's prompt slots before every run.
fn lua_prompt_slots(lua: EventHandle, session: SessionRef) -> PromptSlots {
    Arc::new(move || -> BoxFuture<'static, ResolvedPrompts> {
        let (lua, session) = (lua.clone(), session.clone());
        Box::pin(async move { lua.collect_prompt_slots(Some(session.as_str())).await })
    })
}

#[cfg(test)]
mod tests {
    mod background_e2e;
    mod driver_e2e;
    mod harness;
    // The WP2 safety net is read-only, and still builds its stub by `default()`.
    #[expect(clippy::default_constructed_unit_structs)]
    mod respawn_e2e;

    use std::panic::panic_any;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Instant;

    use maki_agent::headless::Connector;
    use maki_agent::live_session::BACKGROUND_PLAN_WRITE_DENIED;
    use maki_agent::{
        AgentConfig, AgentEvent, AgentInput, AgentMode, AgentSeed, HostPrompt, InputSource,
        ModelSlot, ToolOutputLines,
    };
    use maki_config::PermissionsConfig;
    use maki_config::project::{self, TrustMode};
    use maki_lua::test_support::wait_next;
    use maki_protocol::Mode as SessionMode;
    use maki_providers::provider::{BoxFuture, Provider};
    use maki_providers::{
        AgentError, ModelInfo, ProviderEvent, RequestOptions, StreamResponse, TaskEnd,
        ThinkingConfig, Timeouts,
    };
    use maki_server::{AttachedStack, HostParams};
    use maki_storage::StateDir;
    use test_case::test_case;
    use tokio::sync::Mutex as AsyncMutex;
    use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
    use tokio::sync::oneshot;
    use tokio::task::yield_now;

    use super::shared_queue::{QueueItem, QueuedInput};
    use super::*;
    use crate::app::Mode;
    use crate::app::tests::enter_runtime;

    const LONG_TIMEOUT: Duration = Duration::from_secs(60);
    const SHORT_TIMEOUT: Duration = Duration::from_millis(50);
    const PROBE_TEXT: &str = "probe-through-old-sender";
    const RESTORED_TEXT: &str = "restored-queued-message";
    const RESUMED_HISTORY_TEXT: &str = "resumed-conversation";
    const MODEL_A: &str = "model-a";
    const MODEL_B: &str = "model-b";
    const SPEC_B: &str = "anthropic/model-b";
    const FIRST_PROMPT: &str = "first-turn";
    const SECOND_PROMPT: &str = "second-turn";
    const RECORDER_TOOL: &str = "recording-provider";
    const TURN_OVER: &str = "model recorded, nothing left to stream";
    const NO_CALL: &str = "the agent never reached the provider";
    const NO_TURN_END: &str = "the run never reported that it was over";
    const GATE_CLOSED: &str = "the in-flight call is no longer waiting to be released";
    const SEED_NOT_LIVE: &str = "the respawned session publishes a seed for the app's session";
    const LOST_ID: &str = "toolu_lost_on_exit";
    const AGENT_PANIC: &str = "agent loop panicked";
    const BEHIND_ENDED: &str = "a tab that fell behind the host lost its session";
    const OTHER_TAB_MOVED: &str = "a switch in one tab must not move another tab's model";
    const SWITCH_IN_FLIGHT: &str = "a switch posted mid-flight must still land on the next turn";
    const UNREACHABLE: &str = "no provider serves this model";
    const MODEL_NOT_KEPT: &str = "the tab never took back the model the session stayed on";
    /// No room for one live event, so every event drops the tab's stream.
    const NO_FEED_ROOM: usize = 0;

    /// Hands every session of a tab the provider a slot holds, the way the
    /// WP2 harness builds its scripted one. `gate` parks each connect until
    /// the test drops the gate's sender.
    struct SlotConnector {
        slot: Arc<ArcSwap<ModelSlot>>,
        gate: Option<AsyncMutex<UnboundedReceiver<()>>>,
    }

    impl Connector for SlotConnector {
        fn connect<'a>(
            &'a self,
            _model: &'a mut Model,
            _timeouts: Timeouts,
        ) -> BoxFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
            Box::pin(async move {
                if let Some(gate) = &self.gate {
                    let _ = gate.lock().await.recv().await;
                }
                Ok(Arc::clone(&self.slot.load().provider))
            })
        }
    }

    impl AgentHandles {
        /// The WP2 harness's way in: the host connects every session of the
        /// tab to the provider its slot holds, under the harness's
        /// permissions. The host's stack carries the config and output
        /// lines, which the harness leaves at their defaults like the stack.
        pub(crate) fn spawn(
            model_slot: &Arc<ArcSwap<ModelSlot>>,
            resumed: Resumed,
            _config: AgentConfig,
            _tool_output_lines: ToolOutputLines,
            permissions: &Arc<PermissionManager>,
            lua_handle: EventHandle,
            deps: AgentDeps,
        ) -> Self {
            let connector = SlotConnector {
                slot: Arc::clone(model_slot),
                gate: None,
            };
            spawn_through(connector, resumed, permissions, lua_handle, deps)
        }

        /// The harness's respawn. The tab's sessions keep connecting the way
        /// [`Self::spawn`] set up, so the slot it hands again changes nothing.
        pub(crate) fn respawn(
            &mut self,
            history: Vec<Message>,
            _model_slot: &Arc<ArcSwap<ModelSlot>>,
            _config: AgentConfig,
            _tool_output_lines: ToolOutputLines,
            app: &mut App,
            reason: Respawn,
        ) {
            self.reopen(history, app, reason);
        }
    }

    fn spawn_through(
        connector: SlotConnector,
        resumed: Resumed,
        permissions: &Arc<PermissionManager>,
        lua_handle: EventHandle,
        deps: AgentDeps,
    ) -> AgentHandles {
        let model = connector.slot.load().model.clone();
        let start = TabStart {
            config: SessionConfig {
                model: model.spec(),
                mode: SessionMode::Build,
                thinking: None,
                fast: false,
                yolo: permissions.is_yolo(),
                workflow: false,
                context_window: None,
            },
            model,
            permissions: Arc::clone(permissions),
        };
        let deps = AgentDeps {
            connector: Some(Arc::new(connector)),
            ..deps
        };
        AgentHandles::open(start, resumed, lua_handle, deps)
    }

    /// Never answers, so a run on it only ends by a cancel.
    #[derive(Default)]
    struct StubProvider;

    impl Provider for StubProvider {
        fn stream_message<'a>(
            &'a self,
            _model: &'a Model,
            _messages: &'a [Message],
            _system: &'a str,
            _tools: &'a serde_json::Value,
            _event_tx: &'a UnboundedSender<ProviderEvent>,
            _opts: RequestOptions,
            _session_id: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(std::future::pending())
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn stub_slot() -> Arc<ArcSwap<ModelSlot>> {
        Arc::new(ArcSwap::from_pointee(ModelSlot {
            model: crate::components::test_model(),
            provider: Arc::new(StubProvider),
        }))
    }

    fn stub_spawn_with(initial_history: Vec<Message>) -> (AgentHandles, Arc<ArcSwap<ModelSlot>>) {
        let model_slot = stub_slot();
        let handles = spawn_on(&model_slot, initial_history);
        (handles, model_slot)
    }

    fn stub_spawn() -> (AgentHandles, Arc<ArcSwap<ModelSlot>>) {
        stub_spawn_with(Vec::new())
    }

    fn test_permissions() -> Arc<PermissionManager> {
        Arc::new(PermissionManager::new(
            PermissionsConfig::default(),
            PathBuf::from("/tmp"),
            project::resolve_noninteractive(Path::new("/tmp"), TrustMode::Session).project_config,
            Arc::default(),
        ))
    }

    /// Spawns the host's tasks, so it needs a runtime.
    fn test_deps() -> AgentDeps {
        deps_on(host_params())
    }

    fn host_params() -> HostParams {
        HostParams::attached(StateDir::from_path(env::temp_dir()))
    }

    fn deps_on(params: HostParams) -> AgentDeps {
        let stack = AttachedStack {
            config: AgentConfig::default(),
            tool_output_lines: ToolOutputLines::default(),
            permissions: test_permissions(),
            mcp: None,
            timeouts: Timeouts::default(),
            model_policy: Arc::default(),
            host_prompt: HostPrompt::default(),
        };
        AgentDeps {
            mcp_config_errors: McpConfigErrors::new(PathBuf::new()),
            host: Arc::new(AttachingHost::new(params, stack)),
            connector: None,
        }
    }

    fn spawn_on(
        model_slot: &Arc<ArcSwap<ModelSlot>>,
        initial_history: Vec<Message>,
    ) -> AgentHandles {
        spawn_with(model_slot, initial_history, test_deps())
    }

    fn spawn_with(
        model_slot: &Arc<ArcSwap<ModelSlot>>,
        initial_history: Vec<Message>,
        deps: AgentDeps,
    ) -> AgentHandles {
        AgentHandles::spawn(
            model_slot,
            Resumed {
                history: initial_history,
                ..Resumed::fresh()
            },
            AgentConfig::default(),
            ToolOutputLines::default(),
            &test_permissions(),
            EventHandle::disconnected_for_test(),
            deps,
        )
    }

    fn respawn_with(
        handles: &mut AgentHandles,
        history: Vec<Message>,
        model_slot: &Arc<ArcSwap<ModelSlot>>,
        app: &mut App,
        reason: Respawn,
    ) {
        handles.respawn(
            history,
            model_slot,
            AgentConfig::default(),
            ToolOutputLines::default(),
            app,
            reason,
        );
    }

    fn respawn(handles: &mut AgentHandles, model_slot: &Arc<ArcSwap<ModelSlot>>, app: &mut App) {
        respawn_with(handles, Vec::new(), model_slot, app, Respawn::Restart);
    }

    /// Reports which model the agent handed it, then ends the turn with a
    /// non-retryable error so no stream has to be faked. `gate` parks a call in
    /// flight until the test lets it go, one permit per call.
    struct RecordingProvider {
        calls: Sender<String>,
        gate: Option<AsyncMutex<UnboundedReceiver<()>>>,
    }

    impl Provider for RecordingProvider {
        fn stream_message<'a>(
            &'a self,
            model: &'a Model,
            _messages: &'a [Message],
            _system: &'a str,
            _tools: &'a serde_json::Value,
            _event_tx: &'a UnboundedSender<ProviderEvent>,
            _opts: RequestOptions,
            _session_id: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            let id = model.id.clone();
            Box::pin(async move {
                let _ = self.calls.send(id);
                if let Some(ref gate) = self.gate {
                    gate.lock().await.recv().await.expect(GATE_CLOSED);
                }
                Err(AgentError::Tool {
                    tool: RECORDER_TOOL.into(),
                    message: TURN_OVER.into(),
                })
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    fn recorder() -> (Arc<dyn Provider>, Receiver<String>) {
        let (calls, reported) = channel();
        (Arc::new(RecordingProvider { calls, gate: None }), reported)
    }

    fn gated_recorder() -> (Arc<dyn Provider>, Receiver<String>, UnboundedSender<()>) {
        let (calls, reported) = channel();
        let (release, gate) = unbounded_channel();
        (
            Arc::new(RecordingProvider {
                calls,
                gate: Some(AsyncMutex::new(gate)),
            }),
            reported,
            release,
        )
    }

    fn named_model(model_id: &str) -> Model {
        Model {
            id: model_id.into(),
            ..crate::components::test_model()
        }
    }

    fn slot(model_id: &str, provider: &Arc<dyn Provider>) -> Arc<ModelSlot> {
        Arc::new(ModelSlot {
            model: named_model(model_id),
            provider: Arc::clone(provider),
        })
    }

    fn push_prompt(handles: &AgentHandles, run_id: u64, text: &str) {
        handles.queue.push(QueueItem::Message(QueuedInput {
            text: text.into(),
            input: AgentInput {
                message: text.into(),
                mode: AgentMode::default(),
                images: Vec::new(),
                preamble: Vec::new(),
                earlier: Vec::new(),
                thinking: ThinkingConfig::default(),
                fast: false,
                workflow: false,
                prompt: None,
                source: InputSource::Tui,
            },
            run_id,
            displayed: true,
        }));
    }

    /// The failed turn's `Error` is what says the run is over. Queue the next
    /// prompt before it and the running turn swallows it as an interrupt, so
    /// the second request never happens.
    fn await_turn_end(handles: &mut AgentHandles) {
        loop {
            let envelope = wait_next(&mut handles.agent_rx, LONG_TIMEOUT).expect(NO_TURN_END);
            if matches!(envelope.event, AgentEvent::Error { .. }) {
                return;
            }
        }
    }

    fn drive_turn(
        handles: &mut AgentHandles,
        reported: &Receiver<String>,
        run_id: u64,
        text: &str,
    ) -> String {
        push_prompt(handles, run_id, text);
        let model_id = reported.recv_timeout(LONG_TIMEOUT).expect(NO_CALL);
        await_turn_end(handles);
        model_id
    }

    fn switch_to(handles: &AgentHandles, spec: &str) {
        handles
            .queue
            .configure(ConfigChange::Model { model: spec.into() });
    }

    /// Every tab's session connects its own model, so a switch in one tab
    /// never drags another onto it.
    #[test]
    fn a_model_switch_in_one_tab_leaves_the_other_tab_alone() {
        let _runtime = enter_runtime();
        let (provider_one, reported_one) = recorder();
        let (provider_two, reported_two) = recorder();
        let cell_one = Arc::new(ArcSwap::new(slot(MODEL_A, &provider_one)));
        let cell_two = Arc::new(ArcSwap::new(slot(MODEL_A, &provider_two)));
        let mut handles_one = spawn_on(&cell_one, Vec::new());
        let mut handles_two = spawn_on(&cell_two, Vec::new());

        switch_to(&handles_one, SPEC_B);

        assert_eq!(
            drive_turn(&mut handles_one, &reported_one, 1, FIRST_PROMPT),
            MODEL_B
        );
        assert_eq!(
            drive_turn(&mut handles_two, &reported_two, 1, SECOND_PROMPT),
            MODEL_A,
            "{OTHER_TAB_MOVED}"
        );
    }

    /// The host drops a subscriber that falls behind. That ends no session:
    /// the tab's host subscribes again from where it was, and the tab hears
    /// every run to its end.
    #[test]
    fn a_tab_that_falls_behind_keeps_its_session() {
        let _runtime = enter_runtime();
        let (provider, reported) = recorder();
        let cell = Arc::new(ArcSwap::new(slot(MODEL_A, &provider)));
        let mut params = host_params();
        params.settings.feed_capacity = NO_FEED_ROOM;
        let mut handles = spawn_with(&cell, Vec::new(), deps_on(params));

        drive_turn(&mut handles, &reported, 1, FIRST_PROMPT);
        drive_turn(&mut handles, &reported, 2, SECOND_PROMPT);

        assert!(!handles.is_finished(), "{BEHIND_ENDED}");
    }

    /// A respawn starts the new session on the model the tab shows, so a
    /// pick made before a `/new` or a session load holds after it.
    #[test]
    fn a_respawned_session_runs_on_the_tabs_model() {
        let _runtime = enter_runtime();
        let (provider, reported) = recorder();
        let cell = Arc::new(ArcSwap::new(slot(MODEL_A, &provider)));
        let mut handles = spawn_on(&cell, Vec::new());
        let mut app = crate::app::tests::test_app();
        app.state.update_model(&named_model(MODEL_B));
        respawn(&mut handles, &cell, &mut app);

        assert_eq!(
            drive_turn(&mut handles, &reported, app.run_id, FIRST_PROMPT),
            MODEL_B
        );
    }

    /// The session connects a switch made mid-run at once, and the run
    /// takes it at its next turn, so the request in flight stays on the
    /// model it started with and the next one runs on the switch.
    #[test]
    fn a_switch_during_a_turn_only_applies_to_the_following_turn() {
        let _runtime = enter_runtime();
        let (provider, reported, release) = gated_recorder();
        let cell = Arc::new(ArcSwap::new(slot(MODEL_A, &provider)));
        let mut handles = spawn_on(&cell, Vec::new());

        push_prompt(&handles, 1, FIRST_PROMPT);
        let in_flight = reported.recv_timeout(LONG_TIMEOUT).expect(NO_CALL);
        switch_to(&handles, SPEC_B);
        release.send(()).expect(GATE_CLOSED);
        await_turn_end(&mut handles);
        assert_eq!(in_flight, MODEL_A);

        push_prompt(&handles, 2, SECOND_PROMPT);
        let next = reported.recv_timeout(LONG_TIMEOUT).expect(NO_CALL);
        release.send(()).expect(GATE_CLOSED);
        await_turn_end(&mut handles);
        assert_eq!(next, MODEL_B, "{SWITCH_IN_FLIGHT}");
    }

    /// Senders captured before any respawn (Lua restore replies, clicks) must
    /// still reach the live receiver, and restored queue items must land in
    /// the freshly wired queue, not the one that just died. The respawned
    /// session stays parked connecting its model until the queue has been
    /// checked: running free, it could pop the item first and leave the
    /// queue empty.
    #[test]
    fn respawn_twice_keeps_channel_and_delivers_restored_queue() {
        let _runtime = enter_runtime();
        let (open_connect, gate) = unbounded_channel::<()>();
        let model_slot = stub_slot();
        let connector = SlotConnector {
            slot: Arc::clone(&model_slot),
            gate: Some(AsyncMutex::new(gate)),
        };
        let mut handles = spawn_through(
            connector,
            Resumed::fresh(),
            &test_permissions(),
            EventHandle::disconnected_for_test(),
            test_deps(),
        );
        let pre_gen1_sender =
            maki_agent::EventSender::new(handles.agent_tx.clone(), crate::app::RESTORE_RUN_ID);

        let mut app = crate::app::tests::test_app();
        let run_id_before = app.run_id;
        respawn(&mut handles, &model_slot, &mut app);
        assert_eq!(app.run_id, run_id_before + 1);

        app.state.session_mut().meta.queued_messages = vec![RESTORED_TEXT.into()];
        respawn(&mut handles, &model_slot, &mut app);
        assert_eq!(
            app.run_id,
            run_id_before + 2,
            "each respawn must bump run_id exactly once"
        );
        assert_eq!(
            app.queue.text_messages(),
            [RESTORED_TEXT],
            "the restored item lands in the new queue exactly once"
        );
        drop(open_connect);

        pre_gen1_sender
            .send(AgentEvent::TextDelta {
                text: PROBE_TEXT.into(),
            })
            .expect("pre-generation-1 sender must still deliver after two respawns");

        let mut probe_seen = false;
        let mut consumed_seen = false;
        while !(probe_seen && consumed_seen) {
            let envelope = wait_next(&mut handles.agent_rx, LONG_TIMEOUT)
                .expect("probe or restored queue item never reached the tab channel");
            match envelope.event {
                AgentEvent::TextDelta { ref text } if text == PROBE_TEXT => probe_seen = true,
                AgentEvent::QueueItemConsumed { ref text, .. } => {
                    assert_eq!(text, RESTORED_TEXT);
                    assert_eq!(envelope.run_id, app.run_id);
                    consumed_seen = true;
                }
                _ => {}
            }
        }
    }

    /// If the seeded empty snapshot ever outlived `spawn`, the next checkpoint
    /// would adopt it and wipe a resumed conversation from disk.
    #[test]
    fn spawn_publishes_the_resumed_history_before_the_handles_escape() {
        let _runtime = enter_runtime();
        let (handles, _model_slot) =
            stub_spawn_with(vec![Message::user(RESUMED_HISTORY_TEXT.into())]);
        let snapshot = handles.history.load();
        assert_eq!(
            snapshot.messages.len(),
            1,
            "the seeded empty snapshot must be replaced synchronously"
        );
        assert_eq!(snapshot.messages[0].user_text(), Some(RESUMED_HISTORY_TEXT));
    }

    #[test]
    fn respawn_publishes_the_new_history_into_the_app_mirror() {
        let _runtime = enter_runtime();
        let (mut handles, model_slot) = stub_spawn();
        let mut app = crate::app::tests::test_app();
        respawn_with(
            &mut handles,
            vec![Message::user(RESUMED_HISTORY_TEXT.into())],
            &model_slot,
            &mut app,
            Respawn::Restart,
        );

        let mirror = app
            .shared_history
            .as_ref()
            .expect("respawn wires the live mirror into the app");
        let snapshot = mirror.load();
        assert_eq!(
            snapshot.messages.len(),
            1,
            "a checkpoint right after respawn must not see the seeded empty snapshot"
        );
        assert_eq!(snapshot.messages[0].user_text(), Some(RESUMED_HISTORY_TEXT));
    }

    /// A loaded session's lost notices are queued before its restored prompt
    /// can start a run, so that first run carries them. A restart brings none
    /// back: the meta lags behind the mailbox there.
    #[test_case(Respawn::Load, true ; "load_restores_before_the_queue_runs")]
    #[test_case(Respawn::Restart, false ; "restart_restores_nothing")]
    fn respawn_restores_lost_notices_only_for_a_loaded_session(reason: Respawn, restored: bool) {
        let _runtime = enter_runtime();
        let (provider, _reported) = recorder();
        let cell = Arc::new(ArcSwap::new(slot(MODEL_A, &provider)));
        let mut handles = spawn_on(&cell, Vec::new());
        let mut app = crate::app::tests::test_app();
        let meta = &mut app.state.session_mut().meta;
        meta.pending_background = vec![LOST_ID.into()];
        meta.queued_messages = vec![RESTORED_TEXT.into()];

        respawn_with(&mut handles, Vec::new(), &cell, &mut app, reason);

        let mut observed = false;
        loop {
            let envelope = wait_next(&mut handles.agent_rx, LONG_TIMEOUT).expect(NO_TURN_END);
            match envelope.event {
                AgentEvent::ObservationLine { end, .. } => observed |= end == Some(TaskEnd::Lost),
                AgentEvent::Error { .. } => break,
                _ => {}
            }
        }
        assert_eq!(observed, restored);
    }

    /// A monitor can prompt before the user sends anything, so the seed has to
    /// know whether the chat plans, and its effort, from the moment the
    /// session exists, before it connected. `/new` and loads respawn under a
    /// new id with no settings to inherit.
    #[test]
    fn a_respawned_seed_starts_with_the_chat_settings() {
        let _runtime = enter_runtime();
        let (mut handles, model_slot) = stub_spawn();
        let mut app = crate::app::tests::test_app();
        app.set_mode(Mode::Plan);
        app.state.thinking = ThinkingConfig::Adaptive;

        respawn(&mut handles, &model_slot, &mut app);
        let id = app.state.session.id;
        let seed = AgentSeed::live(id).expect(SEED_NOT_LIVE);
        assert_eq!(seed.chat_opts(), app.request_options());
        assert_eq!(
            AgentSeed::background_write_block(id).as_deref(),
            Some(BACKGROUND_PLAN_WRITE_DENIED)
        );
    }

    /// Connects every model but [`MODEL_B`], which no provider serves.
    struct RefusesModelB {
        provider: Arc<dyn Provider>,
    }

    impl Connector for RefusesModelB {
        fn connect<'a>(
            &'a self,
            model: &'a mut Model,
            _timeouts: Timeouts,
        ) -> BoxFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
            Box::pin(async move {
                if model.id == MODEL_B {
                    return Err(AgentError::Config {
                        message: UNREACHABLE.into(),
                    });
                }
                Ok(Arc::clone(&self.provider))
            })
        }
    }

    /// A tab on the app's own settings, so the host starts where it does.
    fn open_for(app: &App, connector: impl Connector + 'static) -> AgentHandles {
        let deps = AgentDeps {
            connector: Some(Arc::new(connector)),
            ..test_deps()
        };
        AgentHandles::open(
            TabStart::of(app),
            Resumed::fresh(),
            EventHandle::disconnected_for_test(),
            deps,
        )
    }

    /// The pick goes out ahead of the prompt sent after it, so the prompt
    /// runs on the pick.
    #[test]
    fn a_pick_reaches_the_host_ahead_of_the_next_prompt() {
        let _runtime = enter_runtime();
        let (provider, reported) = recorder();
        let mut app = crate::app::tests::test_app();
        let mut handles = open_for(&app, RefusesModelB { provider });
        app.state.update_model(&named_model(MODEL_A));

        handles.sync_config(&app);

        assert_eq!(
            drive_turn(&mut handles, &reported, 1, FIRST_PROMPT),
            MODEL_A
        );
    }

    /// A model the session cannot connect leaves it on the one it had, and
    /// the tab takes that back from the host.
    #[test]
    fn a_failed_switch_takes_the_tab_back_to_the_kept_model() {
        let _runtime = enter_runtime();
        let (provider, _reported) = recorder();
        let mut app = crate::app::tests::test_app();
        let kept = app.state.model.spec();
        let mut handles = open_for(&app, RefusesModelB { provider });
        app.state.update_model(&named_model(MODEL_B));

        handles.sync_config(&app);
        push_prompt(&handles, 1, FIRST_PROMPT);

        while app.state.model.spec() != kept {
            let update = wait_next(&mut handles.host_rx, LONG_TIMEOUT).expect(MODEL_NOT_KEPT);
            if matches!(update, HostUpdate::Config { .. }) {
                handles.follow_config(&mut app);
            }
        }
    }

    #[tokio::test]
    async fn join_all_returns_when_all_tasks_complete() {
        join_all(Vec::new(), LONG_TIMEOUT).await;
        join_all(
            (0..3)
                .map(|_| AbortOnDropHandle::new(tokio::spawn(async {})))
                .collect(),
            LONG_TIMEOUT,
        )
        .await;
    }

    #[test_case(0 ; "panicking_first")]
    #[test_case(2 ; "panicking_last")]
    #[tokio::test]
    async fn join_all_waits_past_a_panicked_task(panic_at: usize) {
        let (done_tx, mut done_rx) = oneshot::channel();
        let mut tasks = vec![
            AbortOnDropHandle::new(tokio::spawn(async {})),
            AbortOnDropHandle::new(tokio::spawn(async move {
                yield_now().await;
                let _ = done_tx.send(());
            })),
        ];
        tasks.insert(
            panic_at,
            AbortOnDropHandle::new(tokio::spawn(async { panic_any(AGENT_PANIC) })),
        );
        let start = Instant::now();

        join_all(tasks, LONG_TIMEOUT).await;

        assert!(start.elapsed() < LONG_TIMEOUT);
        assert_eq!(done_rx.try_recv(), Ok(()));
    }

    #[tokio::test]
    async fn join_all_stuck_task_returns_after_shared_timeout() {
        let start = Instant::now();
        join_all(
            vec![
                AbortOnDropHandle::new(tokio::spawn(async {})),
                AbortOnDropHandle::new(tokio::spawn(std::future::pending::<()>())),
            ],
            SHORT_TIMEOUT,
        )
        .await;
        assert!(start.elapsed() >= SHORT_TIMEOUT);
    }
}
