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
    CallIds, CancelToken, CancelTrigger, Envelope, EventSender, HistorySnapshot, SessionMailbox,
    SharedMessages,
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

use crate::app::{App, RESTORE_RUN_ID};

pub(crate) use self::host::HostUpdate;
use self::host::{TabHost, TabStream};
pub(crate) use self::shared_queue::{QueuedMessage, TabQueue};

const CLIENT_NAME: &str = "maki";
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The WP2 harness still names the tab's session by its old type.
#[cfg(test)]
pub(crate) type AgentHandles = TabSession;

/// Why the WP2 harness reopens a tab. A rewind no longer reopens one, so
/// every reopen takes another session, as a load does.
#[cfg(test)]
pub(crate) enum Respawn {
    Load,
}

/// What every session a tab attaches shares. The host owns the stack they
/// run on, so another session takes these as they are.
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
/// channels are per-tab: [`Self::attach`] reuses them, so anyone still
/// holding a sender (a Lua restore reply, a click, a call an old session
/// moved to the background) can always deliver. Stale events are filtered
/// by `run_id`, not by killing the channel.
pub(crate) struct TabSession {
    pub(crate) agent_rx: UnboundedReceiver<Envelope>,
    pub(crate) agent_tx: UnboundedSender<Envelope>,
    /// What the sessions say, which the serving host passes on to `agent_tx`.
    stream: TabStream,
    /// What the host tells the tab besides the sessions' events: settings
    /// another client changed, refusals, the answers to its side questions
    /// and what a rewind left.
    pub(crate) host_rx: UnboundedReceiver<HostUpdate>,
    /// Where the main chat retries a lapsed login, which the agent waits on
    /// until the host raises auth asks. Permissions are host asks the tab
    /// answers with a command, see [`HostUpdate::Ask`].
    pub(crate) answer_tx: UnboundedSender<String>,
    pub(crate) history: SharedMessages,
    pub(crate) deps: AgentDeps,
    /// The tab's intents for the host: prompts, removals, rewinds and Esc,
    /// which is a watermark on the tab's run ids, and its settings.
    pub(crate) queue: TabQueue,
    /// Ends the session, which Esc never does. Dropping it does too.
    teardown: CancelTrigger,
    mailbox: SessionMailbox,
    /// What the host knows about the session it serves, which the tab's
    /// keeper stamps over the tab's own view on every checkpoint.
    facts: Arc<HostFacts>,
    task: AbortOnDropHandle<()>,
}

impl TabSession {
    /// Only the tab's host task lives here, see [`AgentDeps`].
    pub(crate) fn open(
        start: TabStart,
        resumed: Resumed,
        lua_handle: EventHandle,
        deps: AgentDeps,
    ) -> Self {
        attach_session(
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
        let restore_tx = EventSender::new(self.agent_tx.clone(), RESTORE_RUN_ID);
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

    /// Another session or shutdown: this session is done, whatever it was
    /// in the middle of. What is still queued stays queued for the session
    /// file: once it is withdrawn the host hands nothing more to the session
    /// and the tab sends nothing more. The tab's checkpoints from here on
    /// are the host's to finish once the session ended, see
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

    /// The tab took another session, a load or a `/new`, which runs on the
    /// host from here on, on the app's settings, permissions and Lua handle,
    /// and the one it had ends. A rewind never comes here: the host cuts
    /// the session it serves.
    pub(crate) fn attach(&mut self, history: Vec<Message>, app: &mut App) {
        // The output channel survives the swap, so this bump is the only
        // thing that makes the old session's in-flight envelopes stale. It
        // lives here so no caller can swap without it.
        app.run_id += 1;
        app.runs_from = app.run_id;
        let resumed = Resumed {
            id: SessionRef::from(app.state.session.id),
            history,
            context_size: app.state.context_size,
            frame: app.state.session.frame().cloned(),
            session: None,
            call_ids: CallIds::stored(&app.state.session),
        };
        let new = attach_session(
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
        // has to drain the lost notices with it. A new session has none.
        app.restore_lost_background();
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

/// The tab's session, attached to the host, and the task that serves the
/// tab from it. The mirror and the mailbox are in place before this
/// returns, so a checkpoint never sees a session that is not there yet.
/// The old session's tail the stream relays, with run ids below
/// `runs_from`, is no measure of this one's transcript.
fn attach_session(
    (agent_tx, agent_rx): (UnboundedSender<Envelope>, UnboundedReceiver<Envelope>),
    stream: TabStream,
    start: TabStart,
    resumed: Resumed,
    lua_handle: EventHandle,
    deps: AgentDeps,
    runs_from: u64,
) -> TabSession {
    let Resumed {
        id,
        history,
        context_size,
        frame,
        call_ids,
        session: _,
    } = resumed;
    let TabStart {
        model,
        config,
        permissions,
    } = start;
    // Seeded empty because the host publishes the real snapshot
    // synchronously, before any handle escapes: a checkpoint adopting the
    // empty one would wipe a resumed conversation from disk.
    let mirror: SharedMessages = Arc::new(ArcSwap::from_pointee(HistorySnapshot::default()));
    publish_live_history(id.id(), &mirror);
    let mailbox = SessionMailbox::register(id.id());
    let (teardown, stop) = CancelToken::new();
    let (answer_tx, answers) = unbounded_channel();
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
        transcript: history,
        frame,
        call_ids,
        mirror: Arc::clone(&mirror),
        gauge: ContextGauge::restored(context_size),
        events: stream.sender(),
        answer_tx: answer_tx.clone(),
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
        (Arc::clone(&facts), Arc::clone(&mirror)),
        (queue_feed, posted),
        runs_from,
        updates,
    );
    let task = AbortOnDropHandle::new(tokio::spawn(host.serve(events)));

    TabSession {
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

    use crossterm::event::KeyCode;
    use maki_agent::headless::Connector;
    use maki_agent::live_session::BACKGROUND_PLAN_WRITE_DENIED;
    use maki_agent::permissions::{PermissionAnswer, TaggedAnswer};
    use maki_agent::{
        AgentConfig, AgentEvent, AgentInput, AgentMode, AgentSeed, HostPrompt, InputSource,
        ModelSlot, SubagentInfo, ToolOutputLines, TurnCompleteEvent,
    };
    use maki_config::project::{self, TrustMode};
    use maki_config::{PermissionsConfig, ToolKey};
    use maki_lua::test_support::wait_next;
    use maki_protocol::{Mode as SessionMode, SessionEvent};
    use maki_providers::provider::{BoxFuture, Provider};
    use maki_providers::{
        AgentError, ContentBlock, ImageMediaType, ImageSource, ModelInfo, ProviderEvent,
        RequestOptions, Role, StreamResponse, TaskEnd, ThinkingConfig, Timeouts, TokenUsage,
    };
    use maki_server::{AttachedStack, HostParams};
    use maki_storage::StateDir;
    use serde_json::json;
    use test_case::test_case;
    use tokio::sync::Mutex as AsyncMutex;
    use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
    use tokio::sync::oneshot;
    use tokio::task::yield_now;

    use self::harness::{Step, World, answer, call};
    use super::shared_queue::{QueueItem, QueuedInput};
    use super::*;
    use crate::OpenSession;
    use crate::app::tests::{
        MOVED_ID, RESEARCH_NAME, SLOW_TOOL, cancel_app, enter_runtime, moved_done, subagent_info,
        test_app, tool_start,
    };
    use crate::app::{Mode, Msg, QueuedMessage, SubmitOutcome, turn_response};
    use crate::components::{Action, key, test_model};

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
    const FIRST_ANSWER: &str = "nothing to run";
    const LAST_ANSWER: &str = "the echo came back";
    const IMAGE_DATA: &str = "dGVzdA==";
    const ECHO_PLUGIN: &str = "echo-plugin";
    const ECHO_TOOL: &str = "echo_probe";
    const ECHO_CALL: &str = "toolu_echo";
    const ECHO_SOURCE: &str = r#"
maki.api.register_tool({
  name = "echo_probe",
  description = "Answers at once",
  schema = { type = "object", properties = {} },
  handler = function()
    return "echo"
  end,
})
"#;
    const RECORDER_TOOL: &str = "recording-provider";
    const TURN_OVER: &str = "model recorded, nothing left to stream";
    const NO_CALL: &str = "the agent never reached the provider";
    const NO_TURN_END: &str = "the run never reported that it was over";
    const GATE_CLOSED: &str = "the in-flight call is no longer waiting to be released";
    const SEED_NOT_LIVE: &str = "the attached session publishes a seed for the app's session";
    const RUN_ID_NOT_BUMPED_ONCE: &str = "each attach must bump run_id exactly once";
    const FIRST_SENDER_CLOSED: &str = "a sender from before two attaches must still deliver";
    const NOT_DELIVERED: &str = "the probe or the restored item never reached the tab channel";
    const RESTORED_NOT_ONCE: &str = "the restored item must run in the new session exactly once";
    const MIRROR_NOT_WIRED: &str = "attach wires the live mirror into the app";
    const SEED_SNAPSHOT_SEEN: &str =
        "a checkpoint right after attach must not see the seeded empty snapshot";
    const LOST_ID: &str = "toolu_lost_on_exit";
    const HOST_CWD: &str = "/tmp";
    const TURN_COST: f64 = 0.25;
    const ASKING_CALL: &str = "toolu_asking";
    const ALLOW_ONCE_KEY: char = 'y';
    const OLD_SESSION_HEARD: &str = "the session before the swap still speaks in the new one";
    const NOT_ASKED: &str = "the request never reached the tab or its host never asked";
    const ASKED_BY_THE_TAB: &str = "only the host's ask may open a prompt";
    const NOT_ANSWERED: &str = "the user's answer never reached the subagent";
    const NOTICES_NOT_RESTORED: &str = "a loaded session's lost work never reached its first run";
    const AGENT_PANIC: &str = "agent loop panicked";
    const BEHIND_ENDED: &str = "a tab that fell behind the host lost its session";
    const OTHER_TAB_MOVED: &str = "a switch in one tab must not move another tab's model";
    const SWITCH_IN_FLIGHT: &str = "a switch posted mid-flight must still land on the next turn";
    const UNREACHABLE: &str = "no provider serves this model";
    const MODEL_NOT_KEPT: &str = "the tab never took back the model the session stayed on";
    /// No room for one live event, so every event drops the tab's stream.
    const NO_FEED_ROOM: usize = 0;

    /// Hands every session of a tab the provider a slot holds, the way the
    /// WP2 harness builds its scripted one.
    struct SlotConnector {
        slot: Arc<ArcSwap<ModelSlot>>,
    }

    impl Connector for SlotConnector {
        fn connect<'a>(
            &'a self,
            _model: &'a mut Model,
            _timeouts: Timeouts,
        ) -> BoxFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
            Box::pin(async move { Ok(Arc::clone(&self.slot.load().provider)) })
        }
    }

    impl TabSession {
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
            let model = model_slot.load().model.clone();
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
            let connector = SlotConnector {
                slot: Arc::clone(model_slot),
            };
            let deps = AgentDeps {
                connector: Some(Arc::new(connector)),
                ..deps
            };
            Self::open(start, resumed, lua_handle, deps)
        }

        /// The harness's way to load a session into the tab, see
        /// [`TabSession::attach`]. The tab's sessions keep connecting the way
        /// [`Self::spawn`] set up, so the slot it hands again changes nothing.
        pub(crate) fn respawn(
            &mut self,
            history: Vec<Message>,
            _model_slot: &Arc<ArcSwap<ModelSlot>>,
            _config: AgentConfig,
            _tool_output_lines: ToolOutputLines,
            app: &mut App,
            _reason: Respawn,
        ) {
            self.attach(history, app);
        }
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
            model: test_model(),
            provider: Arc::new(StubProvider),
        }))
    }

    fn stub_spawn_with(initial_history: Vec<Message>) -> (TabSession, Arc<ArcSwap<ModelSlot>>) {
        let model_slot = stub_slot();
        let handles = spawn_on(&model_slot, initial_history);
        (handles, model_slot)
    }

    fn stub_spawn() -> (TabSession, Arc<ArcSwap<ModelSlot>>) {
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

    fn spawn_on(model_slot: &Arc<ArcSwap<ModelSlot>>, initial_history: Vec<Message>) -> TabSession {
        spawn_with(model_slot, initial_history, test_deps())
    }

    fn spawn_with(
        model_slot: &Arc<ArcSwap<ModelSlot>>,
        initial_history: Vec<Message>,
        deps: AgentDeps,
    ) -> TabSession {
        TabSession::spawn(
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

    /// The WP2 scenarios' reopen, through their shim.
    fn respawn(handles: &mut TabSession, model_slot: &Arc<ArcSwap<ModelSlot>>, app: &mut App) {
        handles.respawn(
            Vec::new(),
            model_slot,
            AgentConfig::default(),
            ToolOutputLines::default(),
            app,
            Respawn::Load,
        );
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
            ..test_model()
        }
    }

    fn slot(model_id: &str, provider: &Arc<dyn Provider>) -> Arc<ModelSlot> {
        Arc::new(ModelSlot {
            model: named_model(model_id),
            provider: Arc::clone(provider),
        })
    }

    fn push_prompt(handles: &TabSession, run_id: u64, text: &str) {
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
    fn await_turn_end(handles: &mut TabSession) {
        loop {
            let envelope = wait_next(&mut handles.agent_rx, LONG_TIMEOUT).expect(NO_TURN_END);
            if matches!(envelope.event, AgentEvent::Error { .. }) {
                return;
            }
        }
    }

    fn drive_turn(
        handles: &mut TabSession,
        reported: &Receiver<String>,
        run_id: u64,
        text: &str,
    ) -> String {
        push_prompt(handles, run_id, text);
        let model_id = reported.recv_timeout(LONG_TIMEOUT).expect(NO_CALL);
        await_turn_end(handles);
        model_id
    }

    fn switch_to(handles: &TabSession, spec: &str) {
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

    /// An attach starts the new session on the model the tab shows, so a
    /// pick made before a `/new` or a session load holds after it.
    #[test]
    fn an_attached_session_runs_on_the_tabs_model() {
        let _runtime = enter_runtime();
        let (provider, reported) = recorder();
        let cell = Arc::new(ArcSwap::new(slot(MODEL_A, &provider)));
        let mut handles = spawn_on(&cell, Vec::new());
        let mut app = test_app();
        app.state.update_model(&named_model(MODEL_B));
        handles.attach(Vec::new(), &mut app);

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

    /// Senders captured before any attach (Lua restore replies, clicks)
    /// still reach the live receiver, and a restored item lands in the new
    /// session's queue, not the one that just ended. The host hands it to
    /// the session as soon as it is queued, connected or not, so the panel
    /// may have let it go already. Only the drain after its run proves it
    /// ran exactly once.
    #[test]
    fn attaching_twice_keeps_channel_and_delivers_restored_queue() {
        let _runtime = enter_runtime();
        let (provider, _reported) = recorder();
        let cell = Arc::new(ArcSwap::new(slot(MODEL_A, &provider)));
        let mut handles = spawn_on(&cell, Vec::new());
        let first_sender = EventSender::new(handles.agent_tx.clone(), RESTORE_RUN_ID);

        let mut app = test_app();
        let run_id_before = app.run_id;
        handles.attach(Vec::new(), &mut app);
        assert_eq!(app.run_id, run_id_before + 1, "{RUN_ID_NOT_BUMPED_ONCE}");

        app.state.session_mut().meta.queued_messages = vec![RESTORED_TEXT.into()];
        handles.attach(Vec::new(), &mut app);
        assert_eq!(app.run_id, run_id_before + 2, "{RUN_ID_NOT_BUMPED_ONCE}");

        first_sender
            .send(AgentEvent::TextDelta {
                text: PROBE_TEXT.into(),
            })
            .expect(FIRST_SENDER_CLOSED);

        let mut probe_seen = false;
        let mut drained = false;
        let mut consumed = 0;
        while !(probe_seen && drained) {
            let envelope = wait_next(&mut handles.agent_rx, LONG_TIMEOUT).expect(NOT_DELIVERED);
            match envelope.event {
                AgentEvent::TextDelta { ref text } if text == PROBE_TEXT => probe_seen = true,
                AgentEvent::QueueItemConsumed { ref text, .. } => {
                    assert_eq!(text, RESTORED_TEXT);
                    assert_eq!(envelope.run_id, app.run_id);
                    consumed += 1;
                }
                AgentEvent::QueueDrained => drained |= envelope.run_id == app.run_id,
                _ => {}
            }
        }
        assert_eq!(consumed, 1, "{RESTORED_NOT_ONCE}");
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
    fn attach_publishes_the_new_history_into_the_app_mirror() {
        let _runtime = enter_runtime();
        let (mut handles, _model_slot) = stub_spawn();
        let mut app = test_app();
        handles.attach(vec![Message::user(RESUMED_HISTORY_TEXT.into())], &mut app);

        let mirror = app.shared_history.as_ref().expect(MIRROR_NOT_WIRED);
        let snapshot = mirror.load();
        assert_eq!(snapshot.messages.len(), 1, "{SEED_SNAPSHOT_SEEN}");
        assert_eq!(snapshot.messages[0].user_text(), Some(RESUMED_HISTORY_TEXT));
    }

    fn text(text: &str) -> AgentEvent {
        AgentEvent::TextDelta { text: text.into() }
    }

    fn billed_turn() -> AgentEvent {
        AgentEvent::TurnComplete(Box::new(TurnCompleteEvent {
            message: Message::default(),
            usage: TokenUsage::default(),
            model: MODEL_A.into(),
            provider: Arc::default(),
            cost: Some(TURN_COST),
            subsidised_list_cost: None,
            context_size: None,
            context_window: 0,
            stop_reason: None,
        }))
    }

    /// The tab's channel outlives the swap, and so does what the session before
    /// it left running. None of that is a row, a bill or news of the new one.
    #[test]
    fn a_session_swapped_in_hears_only_its_own_runs() {
        let _runtime = enter_runtime();
        let (mut handles, _model_slot) = stub_spawn();
        let mut app = test_app();
        let old_run = app.run_id;
        let storage = StateDir::from_path(env::temp_dir());
        let fresh = OpenSession::fresh(&test_model().spec(), HOST_CWD, &storage);
        let history = app.apply_loaded_session(fresh, &test_model());
        handles.attach(history, &mut app);

        let mut told = 0;
        let mut say = |app: &mut App, run_id| {
            for event in [text(PROBE_TEXT), billed_turn()] {
                let envelope = Envelope {
                    event,
                    subagent: None,
                    run_id,
                };
                app.hear(envelope, |_| told += 1);
            }
            app.main_chat().flush();
            told
        };
        assert_eq!(say(&mut app, old_run), 0, "{OLD_SESSION_HEARD}");
        assert_eq!(app.main_chat().message_count(), 0, "{OLD_SESSION_HEARD}");
        assert_eq!(app.state.cost, None, "{OLD_SESSION_HEARD}");

        let new_run = app.run_id;
        assert!(say(&mut app, new_run) > 0);
        assert_eq!(app.main_chat().last_message_text(), PROBE_TEXT);
        assert_eq!(app.state.cost, Some(TURN_COST));
    }

    /// Runs a prompt typed in `app` on the host, and hands over all that came
    /// on the tab's stream until the host had nothing left to run.
    fn all_said_of(world: &mut World, app: &mut App, prompt: &str) -> Vec<Envelope> {
        let typed = QueuedMessage {
            text: prompt.into(),
            images: Vec::new(),
        };
        assert!(matches!(
            app.submit_prompt(typed),
            SubmitOutcome::Started(_)
        ));
        push_prompt(&world.handles, app.run_id, prompt);
        let mut said = Vec::new();
        loop {
            let envelope = wait_next(&mut world.handles.agent_rx, LONG_TIMEOUT).expect(NO_TURN_END);
            if matches!(envelope.event, AgentEvent::QueueDrained) {
                return said;
            }
            said.push(envelope);
        }
    }

    /// The images of a reply, the usage on the last call's row and the answer
    /// a notification quotes are drawn from what the run commits, each run
    /// under an id of its own. What a run commits after Esc draws nothing.
    #[test_case(false ; "followed")]
    #[test_case(true ; "cut_by_esc")]
    fn only_the_run_the_tab_follows_draws_what_it_commits(is_cut: bool) {
        let mut calling = call(ECHO_CALL, ECHO_TOOL, json!({}));
        let image = ImageSource::new(ImageMediaType::Png, Arc::from(IMAGE_DATA));
        calling
            .message
            .content
            .insert(0, ContentBlock::image(image.clone()));
        let steps = [answer(FIRST_ANSWER), calling, answer(LAST_ANSWER)];
        let mut world = World::start(
            ECHO_PLUGIN,
            ECHO_SOURCE,
            steps.into_iter().map(Step::new).collect(),
        );
        let mut app = test_app();

        let mut answers = Vec::new();
        for prompt in [FIRST_PROMPT, SECOND_PROMPT] {
            for envelope in all_said_of(&mut world, &mut app, prompt) {
                let call_ended = matches!(envelope.event, AgentEvent::ToolDone(_));
                app.hear(envelope, |event| {
                    if let SessionEvent::MessageCommitted(committed) = event
                        && committed.message.role == Role::Assistant
                    {
                        answers.extend(turn_response(&committed.message));
                    }
                });
                if is_cut && call_ended {
                    cancel_app(&mut app);
                }
            }
        }

        let chat = app.main_chat();
        let drawn: Vec<_> = (0..chat.message_count())
            .filter_map(|index| chat.message_at(index))
            .flat_map(|row| &row.images)
            .collect();
        assert_eq!(drawn, [&image]);
        assert_eq!(chat.tool_turn_usage(ECHO_CALL).is_none(), is_cut);
        let quoted: &[&str] = if is_cut {
            &[FIRST_ANSWER]
        } else {
            &[FIRST_ANSWER, LAST_ANSWER]
        };
        assert_eq!(answers, quoted);
    }

    /// Both the tab and its host hear a subagent of a moved call ask. The host
    /// alone puts it to the user, and the answer goes back through it.
    #[test]
    fn a_moved_call_that_asks_prompts_the_user_once() {
        let _runtime = enter_runtime();
        let (mut handles, _model_slot) = stub_spawn();
        let mut app = test_app();
        handles.apply_to_app(&mut app);
        let (answer_tx, mut answers) = unbounded_channel();
        let asker = SubagentInfo {
            answer_tx: Some(answer_tx),
            ..subagent_info(MOVED_ID, RESEARCH_NAME)
        };
        let request = AgentEvent::PermissionRequest {
            id: ASKING_CALL.into(),
            tool: ToolKey::native(SLOW_TOOL),
            scopes: vec![SLOW_TOOL.into()],
            reason: None,
        };
        let run_id = app.run_id;
        for (event, subagent) in [
            (tool_start(MOVED_ID, SLOW_TOOL), None),
            (moved_done(MOVED_ID), None),
            (request, Some(asker)),
        ] {
            let envelope = Envelope {
                event,
                subagent,
                run_id,
            };
            handles.stream.sender().send(envelope).unwrap();
        }

        let mut requested = false;
        while !requested {
            let envelope = wait_next(&mut handles.agent_rx, LONG_TIMEOUT).expect(NOT_ASKED);
            requested = matches!(envelope.event, AgentEvent::PermissionRequest { .. });
            app.hear(envelope, |_| {});
        }
        assert_eq!(app.attention(), None, "{ASKED_BY_THE_TAB}");

        let mut asked = Vec::new();
        loop {
            match wait_next(&mut handles.host_rx, LONG_TIMEOUT).expect(NOT_ASKED) {
                HostUpdate::Ask {
                    id,
                    subagent,
                    permission,
                } => {
                    asked.push(subagent.clone());
                    app.host_permission(id, subagent, *permission);
                    let actions = app.update(Msg::Key(key(KeyCode::Char(ALLOW_ONCE_KEY))));
                    let Ok([Action::AnswerAsk { ask, answer }]) = <[Action; 1]>::try_from(actions)
                    else {
                        panic!("{NOT_ANSWERED}");
                    };
                    handles.queue.answer(ask, answer);
                }
                HostUpdate::AskResolved { .. } => break,
                _ => {}
            }
        }
        assert_eq!(asked, [Some(MOVED_ID.to_owned())]);
        let answer = wait_next(&mut answers, LONG_TIMEOUT).expect(NOT_ANSWERED);
        assert_eq!(
            TaggedAnswer::decode(&answer).map(|tagged| (tagged.request_id, tagged.answer)),
            Some((ASKING_CALL.to_owned(), PermissionAnswer::AllowOnce))
        );
        assert!(answers.is_empty());
    }

    /// A loaded session's lost notices are queued before its restored prompt
    /// can start a run, so that first run carries them.
    #[test]
    fn a_loaded_session_restores_its_lost_notices_before_its_queue_runs() {
        let _runtime = enter_runtime();
        let (provider, _reported) = recorder();
        let cell = Arc::new(ArcSwap::new(slot(MODEL_A, &provider)));
        let mut handles = spawn_on(&cell, Vec::new());
        let mut app = test_app();
        let meta = &mut app.state.session_mut().meta;
        meta.pending_background = vec![LOST_ID.into()];
        meta.queued_messages = vec![RESTORED_TEXT.into()];

        handles.attach(Vec::new(), &mut app);

        let mut observed = false;
        loop {
            let envelope = wait_next(&mut handles.agent_rx, LONG_TIMEOUT).expect(NO_TURN_END);
            match envelope.event {
                AgentEvent::ObservationLine { end, .. } => observed |= end == Some(TaskEnd::Lost),
                AgentEvent::Error { .. } => break,
                _ => {}
            }
        }
        assert!(observed, "{NOTICES_NOT_RESTORED}");
    }

    /// A monitor can prompt before the user sends anything, so the seed has to
    /// know whether the chat plans, and its effort, from the moment the
    /// session exists, before it connected. `/new` and loads attach under a
    /// new id with no settings to inherit.
    #[test]
    fn an_attached_seed_starts_with_the_chat_settings() {
        let _runtime = enter_runtime();
        let (mut handles, _model_slot) = stub_spawn();
        let mut app = test_app();
        app.set_mode(Mode::Plan);
        app.state.thinking = ThinkingConfig::Adaptive;

        handles.attach(Vec::new(), &mut app);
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
    fn open_for(app: &App, connector: impl Connector + 'static) -> TabSession {
        let deps = AgentDeps {
            connector: Some(Arc::new(connector)),
            ..test_deps()
        };
        TabSession::open(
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
        let mut app = test_app();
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
        let mut app = test_app();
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
