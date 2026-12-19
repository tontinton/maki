mod host;
pub(crate) mod model_slots;
pub(crate) mod shared_queue;

use std::env;
use std::mem;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use maki_agent::agent::publish_live_history;
use maki_agent::headless::{AttachedParams, PromptSlots};
use maki_agent::mcp::McpSession;
use maki_agent::permissions::PermissionManager;
use maki_agent::prompt::ResolvedPrompts;
use maki_agent::session::Resumed;
use maki_agent::{
    AgentConfig, AgentSeed, CancelToken, CancelTrigger, Envelope, History, HistorySnapshot,
    HostPrompt, McpCommand, McpConfigErrors, McpHandle, McpSnapshotReader, SessionMailbox,
    SharedMessages, ToolOutputLines,
};
use maki_config::ModelPolicy;
use maki_lua::EventHandle;
use maki_protocol::{AskKinds, Attendance, ClientInfo, ClientKind, Subscriber, UiSupport};
use maki_providers::provider::BoxFuture;
use maki_providers::{ContextGauge, Message, Timeouts};
use maki_server::persist::HostFacts;
use maki_server::{AttachRequest, Attached, LocalHost};
use maki_storage::id::SessionRef;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_util::task::AbortOnDropHandle;
use tracing::{info, warn};

use crate::app::App;

use self::host::{TabHost, TabStream};
pub(crate) use self::model_slots::ModelSlots;
pub(crate) use self::shared_queue::{QueuedMessage, TabQueue};
pub(crate) use maki_agent::ModelSlot;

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

/// What every loop a tab spawns shares: MCP is started once by the event
/// loop and shut down at exit, so a respawn hands these on as they are.
#[derive(Clone)]
pub(crate) struct AgentDeps {
    pub(crate) mcp_handle: Option<McpHandle>,
    pub(crate) mcp_config_errors: McpConfigErrors,
    pub(crate) timeouts: Timeouts,
    pub(crate) model_policy: Arc<ModelPolicy>,
    /// Main agent only, so it stays off [`AgentSeed`], which subagents see.
    pub(crate) host_prompt: Arc<HostPrompt>,
    /// The host every tab's session runs on.
    pub(crate) host: Arc<LocalHost>,
}

impl AgentDeps {
    fn seed(
        &self,
        resumed: &Resumed,
        model_slot: &Arc<ArcSwap<ModelSlot>>,
        config: AgentConfig,
        tool_output_lines: ToolOutputLines,
        permissions: &Arc<PermissionManager>,
    ) -> AgentSeed {
        let mcp = self
            .mcp_handle
            .clone()
            .map(|handle| McpSession::new(handle, &resumed.history));
        AgentSeed::new(
            resumed.id.clone(),
            Arc::clone(model_slot),
            config,
            tool_output_lines,
            Arc::clone(permissions),
            mcp,
            self.timeouts,
            Arc::clone(&self.model_policy),
        )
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
    /// Where the main chat answers its asks. A permission's answer reaches
    /// the host as a command, see [`TabHost`], and the rest reach the agent
    /// until every ask is a command.
    pub(crate) answer_tx: UnboundedSender<String>,
    pub(crate) history: SharedMessages,
    pub(crate) deps: AgentDeps,
    /// The tab's intents for the host: prompts, removals and Esc, which is
    /// a watermark on the tab's run ids.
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
    pub(crate) fn spawn(
        model_slot: &Arc<ArcSwap<ModelSlot>>,
        resumed: Resumed,
        config: AgentConfig,
        tool_output_lines: ToolOutputLines,
        permissions: &Arc<PermissionManager>,
        lua_handle: EventHandle,
        deps: AgentDeps,
    ) -> Self {
        let seed = deps.seed(&resumed, model_slot, config, tool_output_lines, permissions);
        spawn_agent_internal(
            unbounded_channel(),
            TabStream::default(),
            seed,
            resumed,
            lua_handle,
            deps,
            Spawned::First,
        )
    }

    pub(crate) fn mcp_reader(&self) -> McpSnapshotReader {
        self.deps
            .mcp_handle
            .as_ref()
            .map(McpHandle::reader)
            .unwrap_or_else(McpSnapshotReader::empty)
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
        self.publish_chat_settings(app);
    }

    /// Background subagents read the chat's mode and thinking from the seed. A
    /// fresh runtime gets them right away, before any monitor can look. The
    /// event loop then sends them again on every pass, so code that changes a
    /// setting never has to remember to.
    pub(crate) fn publish_chat_settings(&self, app: &App) {
        if let Some(seed) = self.mailbox.seed() {
            seed.set_chat_settings(app.request_options(), &app.agent_mode());
        }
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

    pub(crate) fn send_mcp(&self, cmd: McpCommand) {
        if let Some(ref h) = self.deps.mcp_handle {
            h.send(cmd);
        }
    }

    pub(crate) fn mailbox(&self) -> &SessionMailbox {
        &self.mailbox
    }

    /// Outlives the host task, so a shutdown reads what it finished with.
    pub(crate) fn facts(&self) -> Arc<HostFacts> {
        Arc::clone(&self.facts)
    }

    /// The new runtime runs under the app's permissions and Lua handle.
    pub(crate) fn respawn(
        &mut self,
        history: Vec<Message>,
        model_slot: &Arc<ArcSwap<ModelSlot>>,
        config: AgentConfig,
        tool_output_lines: ToolOutputLines,
        app: &mut App,
        reason: Respawn,
    ) {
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
        let seed = self.deps.seed(
            &resumed,
            model_slot,
            config,
            tool_output_lines,
            &app.permissions,
        );
        let new = spawn_agent_internal(
            (
                self.agent_tx.clone(),
                mem::replace(&mut self.agent_rx, unbounded_channel().1),
            ),
            self.stream.clone(),
            seed,
            resumed,
            app.lua_event_handle.clone(),
            self.deps.clone(),
            Spawned::Respawn {
                runs_from: app.run_id,
            },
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

/// Which of a tab's runtimes this is.
enum Spawned {
    First,
    /// After a login or a session swap. It reloads auth before its first run,
    /// and the old runtime's tail it relays, with run ids below `runs_from`,
    /// is no measure of this one's transcript.
    Respawn {
        runs_from: u64,
    },
}

/// The tab's runtime, attached to the host, and the task that serves the
/// tab from it. The mirror, the mailbox and the seed are in place before
/// this returns, so a checkpoint or a monitor never sees a session that is
/// not there yet.
fn spawn_agent_internal(
    (agent_tx, agent_rx): (UnboundedSender<Envelope>, UnboundedReceiver<Envelope>),
    stream: TabStream,
    seed: AgentSeed,
    resumed: Resumed,
    lua_handle: EventHandle,
    deps: AgentDeps,
    spawned: Spawned,
) -> AgentHandles {
    let (reload_auth, runs_from) = match spawned {
        Spawned::First => (false, 0),
        Spawned::Respawn { runs_from } => (true, runs_from),
    };
    let Resumed {
        id,
        history,
        context_size,
        frame,
        ..
    } = resumed;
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
    // The registry only holds the seed weakly, so plugins can reach it for
    // exactly as long as the runtime lives.
    let seed = mailbox.publish_seed(seed);
    let (teardown, stop) = CancelToken::new();
    let (runtime_answers, answers) = unbounded_channel();
    let (answer_tx, tab_answers) = unbounded_channel();
    let Attached {
        session,
        events,
        feed,
    } = deps.host.attach(AttachRequest {
        params: AttachedParams {
            seed,
            mailbox: mailbox.clone(),
            history,
            gauge: ContextGauge::restored(context_size),
            events: stream.sender(),
            answer_tx: runtime_answers.clone(),
            answers,
            host_prompt: HostPrompt::clone(&deps.host_prompt),
            prompt_slots: lua_prompt_slots(lua_handle, id),
            reload_auth,
            runs_from,
            stop: stop.clone(),
        },
        cwd: env::current_dir().unwrap_or_default(),
        history: transcript,
        title: None,
        subscriber: tui_subscriber(),
    });
    let session = Arc::new(session);
    let (queue, queue_feed, posted) = shared_queue::queue(Some(Arc::clone(&session)));
    let facts = HostFacts::new(
        mailbox.clone(),
        queue_feed.steering(),
        context_size,
        runs_from,
    );
    stream.route(runs_from, feed, Arc::clone(&facts));
    let host = TabHost::new(
        (stream.clone(), agent_tx.clone()),
        session,
        (tab_answers, runtime_answers),
        (Arc::clone(&facts), Arc::clone(&mirror)),
        (queue_feed, posted),
        runs_from,
    );
    if let Some(mcp) = deps.mcp_handle.clone() {
        tokio::spawn(host::authenticate_mcp(mcp, stop));
    }
    let task = AbortOnDropHandle::new(tokio::spawn(host.serve(events)));

    AgentHandles {
        agent_rx,
        agent_tx,
        stream,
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
    mod respawn_e2e;

    use std::panic::panic_any;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Instant;

    use maki_agent::live_session::BACKGROUND_PLAN_WRITE_DENIED;
    use maki_agent::{AgentEvent, AgentInput, AgentMode, AgentSeed, InputSource};
    use maki_config::PermissionsConfig;
    use maki_config::project::{self, TrustMode};
    use maki_lua::test_support::wait_next;
    use maki_providers::provider::{BoxFuture, Provider};
    use maki_providers::{
        AgentError, Model, ModelInfo, ProviderEvent, RequestOptions, StreamResponse, TaskEnd,
        ThinkingConfig,
    };
    use maki_server::HostParams;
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
    const FIRST_PROMPT: &str = "first-turn";
    const SECOND_PROMPT: &str = "second-turn";
    const RECORDER_TOOL: &str = "recording-provider";
    const TURN_OVER: &str = "model recorded, nothing left to stream";
    const NO_CALL: &str = "the agent never reached the provider";
    const NO_TURN_END: &str = "the run never reported that it was over";
    const GATE_CLOSED: &str = "the in-flight call is no longer waiting to be released";
    const SEED_NOT_LIVE: &str = "the respawned loop publishes a seed for the app's session";
    const LOST_ID: &str = "toolu_lost_on_exit";
    const AGENT_PANIC: &str = "agent loop panicked";
    const BEHIND_ENDED: &str = "a tab that fell behind the host lost its session";
    /// No room for one live event, so every event drops the tab's stream.
    const NO_FEED_ROOM: usize = 0;

    /// `auth_gate` parks a respawned loop in `reload_auth`, before it reads
    /// its queue, until the test drops the gate's sender.
    #[derive(Default)]
    struct StubProvider {
        auth_gate: Option<AsyncMutex<UnboundedReceiver<()>>>,
    }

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

        fn reload_auth(&self) -> BoxFuture<'_, Result<(), AgentError>> {
            Box::pin(async {
                if let Some(ref gate) = self.auth_gate {
                    let _ = gate.lock().await.recv().await;
                }
                Ok(())
            })
        }
    }

    fn stub_spawn() -> (AgentHandles, Arc<ArcSwap<ModelSlot>>) {
        stub_spawn_with(Vec::new())
    }

    fn stub_spawn_with(initial_history: Vec<Message>) -> (AgentHandles, Arc<ArcSwap<ModelSlot>>) {
        stub_spawn_on(StubProvider::default(), initial_history)
    }

    fn stub_spawn_on(
        provider: StubProvider,
        initial_history: Vec<Message>,
    ) -> (AgentHandles, Arc<ArcSwap<ModelSlot>>) {
        let model_slot = Arc::new(ArcSwap::from_pointee(ModelSlot {
            model: crate::components::test_model(),
            provider: Arc::new(provider),
        }));
        let handles = spawn_on(&model_slot, initial_history);
        (handles, model_slot)
    }

    /// Spawns the host's tasks, so it needs a runtime.
    fn test_deps() -> AgentDeps {
        deps_on(host_params())
    }

    fn host_params() -> HostParams {
        HostParams::attached(StateDir::from_path(env::temp_dir()))
    }

    fn deps_on(params: HostParams) -> AgentDeps {
        AgentDeps {
            mcp_handle: None,
            mcp_config_errors: McpConfigErrors::new(PathBuf::new()),
            timeouts: Timeouts::default(),
            model_policy: Arc::new(ModelPolicy::default()),
            host_prompt: Arc::default(),
            host: Arc::new(LocalHost::new(params)),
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
        let permissions = Arc::new(PermissionManager::new(
            PermissionsConfig::default(),
            PathBuf::from("/tmp"),
            project::resolve_noninteractive(Path::new("/tmp"), TrustMode::Session).project_config,
            Arc::default(),
        ));
        AgentHandles::spawn(
            model_slot,
            Resumed {
                history: initial_history,
                ..Resumed::fresh()
            },
            AgentConfig::default(),
            ToolOutputLines::default(),
            &permissions,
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

    fn slot(model_id: &str, provider: &Arc<dyn Provider>) -> Arc<ModelSlot> {
        Arc::new(ModelSlot {
            model: Model {
                id: model_id.into(),
                ..crate::components::test_model()
            },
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

    /// The regression the per-runtime cell fixed. With one process-wide slot,
    /// picking a model in one tab dragged every other tab onto it.
    #[test]
    fn a_model_swap_in_one_tab_leaves_the_other_tab_alone() {
        let _runtime = enter_runtime();
        let (provider_one, reported_one) = recorder();
        let (provider_two, reported_two) = recorder();
        let cell_one = Arc::new(ArcSwap::new(slot(MODEL_A, &provider_one)));
        let cell_two = Arc::new(ArcSwap::new(slot(MODEL_A, &provider_two)));
        let mut handles_one = spawn_on(&cell_one, Vec::new());
        let mut handles_two = spawn_on(&cell_two, Vec::new());

        cell_one.store(slot(MODEL_B, &provider_one));

        assert_eq!(
            drive_turn(&mut handles_one, &reported_one, 1, FIRST_PROMPT),
            MODEL_B
        );
        assert_eq!(
            drive_turn(&mut handles_two, &reported_two, 1, SECOND_PROMPT),
            MODEL_A,
            "a swap on one runtime's cell must not move another runtime's model"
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

    /// `respawn` hands the new loop the cell, not the model inside it. Captured
    /// by value, a `/model` pick after a `/new` or a session load would be
    /// ignored until something respawned the agent again.
    #[test]
    fn a_swap_after_respawn_still_reaches_the_new_agent() {
        let _runtime = enter_runtime();
        let (provider, reported) = recorder();
        let cell = Arc::new(ArcSwap::new(slot(MODEL_A, &provider)));
        let mut handles = spawn_on(&cell, Vec::new());
        let mut app = crate::app::tests::test_app();
        respawn(&mut handles, &cell, &mut app);

        cell.store(slot(MODEL_B, &provider));
        assert_eq!(
            drive_turn(&mut handles, &reported, app.run_id, FIRST_PROMPT),
            MODEL_B
        );
    }

    /// The loop reads its cell at the start of every run rather than keeping
    /// the model it spawned with, so a pick made mid-flight leaves the running
    /// turn alone and still shows up on the next one.
    #[test]
    fn a_swap_during_a_turn_only_applies_to_the_following_turn() {
        let _runtime = enter_runtime();
        let (provider, reported, release) = gated_recorder();
        let cell = Arc::new(ArcSwap::new(slot(MODEL_A, &provider)));
        let mut handles = spawn_on(&cell, Vec::new());

        push_prompt(&handles, 1, FIRST_PROMPT);
        let in_flight = reported.recv_timeout(LONG_TIMEOUT).expect(NO_CALL);
        cell.store(slot(MODEL_B, &provider));
        release.send(()).expect(GATE_CLOSED);
        await_turn_end(&mut handles);
        assert_eq!(in_flight, MODEL_A);

        push_prompt(&handles, 2, SECOND_PROMPT);
        let next = reported.recv_timeout(LONG_TIMEOUT).expect(NO_CALL);
        release.send(()).expect(GATE_CLOSED);
        await_turn_end(&mut handles);
        assert_eq!(
            next, MODEL_B,
            "a swap stored mid-flight must still land on the next turn"
        );
    }

    /// Senders captured before any respawn (Lua restore replies, clicks) must
    /// still reach the live receiver, and restored queue items must land in
    /// the freshly wired queue, not the one that just died. The respawned
    /// loop stays parked in `reload_auth` until the queue has been checked:
    /// running free, it could pop the item first and leave the queue empty.
    #[test]
    fn respawn_twice_keeps_channel_and_delivers_restored_queue() {
        let _runtime = enter_runtime();
        let (open_auth, auth_gate) = unbounded_channel::<()>();
        let (mut handles, model_slot) = stub_spawn_on(
            StubProvider {
                auth_gate: Some(AsyncMutex::new(auth_gate)),
            },
            Vec::new(),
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
        drop(open_auth);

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
    /// know whether the chat plans, and its effort, from the moment the loop
    /// exists.
    /// `/new` and loads respawn under a new id with no settings to inherit.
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
