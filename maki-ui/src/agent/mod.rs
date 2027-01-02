mod agent_loop;
pub(crate) mod model_slots;
mod run_cancels;
pub(crate) mod shared_queue;

use std::mem;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use maki_agent::mcp::McpSession;
use maki_agent::permissions::PermissionManager;
use maki_agent::session::Resumed;
use maki_agent::{
    AgentConfig, AgentSeed, CancelMap, Envelope, HistorySnapshot, HostPrompt, McpCommand,
    McpConfigErrors, McpHandle, McpSnapshotReader, SessionMailbox, SharedMessages, ToolOutputLines,
};
use maki_config::ModelPolicy;
use maki_lua::EventHandle;
use maki_storage::id::SessionRef;
use maki_storage::usage::UsageLog;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::mpsc::unbounded_channel;

use self::run_cancels::RunCancels;
use maki_providers::{Message, Timeouts};
use tokio_util::task::AbortOnDropHandle;
use tracing::{info, warn};

use crate::app::App;

use self::agent_loop::{AgentLoop, LoopEnds};
pub(crate) use self::model_slots::ModelSlots;
pub(crate) use self::shared_queue::{QueueSender, QueuedMessage};
pub(crate) use maki_agent::ModelSlot;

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
    /// Where a run's rounds are recorded, `None` when a run records nothing.
    pub(crate) usage: Option<UsageSite>,
}

/// Where a session's usage ledger lives. The session id is not part of it, so
/// a respawn builds a fresh ledger for the session it starts rather than
/// appending to the one it replaced.
#[derive(Clone)]
pub(crate) struct UsageSite {
    pub(crate) sessions_dir: PathBuf,
    /// Shared with the tab, so a `/cd` mid-session re-stamps later rounds.
    pub(crate) cwd: Arc<ArcSwap<String>>,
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

/// Input channels (`answer_tx`, `queue`) are per-agent, so an old loop can
/// never steal new input. The output channel (`agent_tx`/`agent_rx`) is
/// per-tab: `respawn` reuses it, so anyone still holding a sender (a Lua
/// restore reply, a click, an old agent winding down) can always deliver.
/// Stale events are filtered by `run_id`, not by killing the channel.
pub(crate) struct AgentHandles {
    pub(crate) agent_rx: UnboundedReceiver<Envelope>,
    pub(crate) agent_tx: UnboundedSender<Envelope>,
    pub(crate) answer_tx: UnboundedSender<String>,
    pub(crate) history: SharedMessages,
    pub(crate) deps: AgentDeps,
    pub(crate) queue: QueueSender,
    cancels: Arc<RunCancels>,
    subagent_cancels: Arc<CancelMap<String>>,
    mailbox: SessionMailbox,
    task: AbortOnDropHandle<()>,
}

impl AgentHandles {
    /// Only the agent loop task lives here, see [`AgentDeps`].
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
        spawn_agent_internal(unbounded_channel(), seed, resumed, lua_handle, deps, false)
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
        if let Some(site) = &self.deps.usage {
            // A load respawns into the same cell, so reseed it with the cwd of the
            // session the tab now holds instead of the one the tab started in.
            site.cwd.store(Arc::new(app.state.session.cwd.clone()));
            app.usage_cwd = Some(Arc::clone(&site.cwd));
        }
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
    /// fresh loop gets them right away, before any monitor can look. The event
    /// loop then sends them again on every pass, so code that changes a
    /// setting never has to remember to.
    pub(crate) fn publish_chat_settings(&self, app: &App) {
        if let Some(seed) = self.mailbox.seed() {
            seed.set_chat_settings(app.request_options(), &app.agent_mode());
        }
    }

    /// Esc: stops {run_id} and everything queued behind it.
    pub(crate) fn cancel_run(&self, run_id: u64) {
        self.cancels.cancel(run_id);
    }

    pub(crate) fn cancel_subagent(&self, tool_use_id: String) {
        self.subagent_cancels.cancel(tool_use_id);
    }

    /// Respawn or shutdown: this loop is done, whatever it was in the middle of.
    pub(crate) fn cancel_all(&self) {
        self.cancels.cancel_all();
        self.subagent_cancels.cancel_all();
    }

    pub(crate) fn send_mcp(&self, cmd: McpCommand) {
        if let Some(ref h) = self.deps.mcp_handle {
            h.send(cmd);
        }
    }

    pub(crate) fn mailbox(&self) -> &SessionMailbox {
        &self.mailbox
    }

    /// The new loop runs under the app's permissions and Lua handle.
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
        // thing that makes the old loop's in-flight envelopes stale. It lives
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
            seed,
            resumed,
            app.lua_event_handle.clone(),
            self.deps.clone(),
            true,
        );
        let old = mem::replace(self, new);
        // Repoint the app at the new queue before dropping `old`, otherwise the app keeps
        // the last old `QueueSender` alive and the old loop parks on its notify receiver forever.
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

    /// Hand back the agent task, dropping every channel so the loop can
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

fn spawn_agent_internal(
    (agent_tx, agent_rx): (UnboundedSender<Envelope>, UnboundedReceiver<Envelope>),
    seed: AgentSeed,
    resumed: Resumed,
    lua_handle: EventHandle,
    deps: AgentDeps,
    reload_auth: bool,
) -> AgentHandles {
    let (answer_tx, answer_rx) = unbounded_channel::<String>();
    let (queue_tx, queue_rx, notify_rx) = shared_queue::queue();
    // Seeded empty because `AgentLoop::new` below publishes the real snapshot
    // synchronously, before any handle escapes.
    let shared_history: SharedMessages =
        Arc::new(ArcSwap::from_pointee(HistorySnapshot::default()));
    maki_agent::agent::publish_live_history(resumed.id.id(), &shared_history);
    let cancels = RunCancels::new();
    let subagent_cancels: Arc<CancelMap<String>> = Arc::new(CancelMap::new());
    let mailbox = SessionMailbox::register(resumed.id.id());

    // Built per spawn rather than held on the deps, because a respawn clones
    // the deps and would otherwise keep appending to the session it replaced.
    let usage = deps.usage.as_ref().map(|site| {
        Arc::new(UsageLog::new(
            site.sessions_dir.clone(),
            resumed.id.id(),
            Arc::clone(&site.cwd),
        ))
    });

    let provider = Arc::clone(&seed.model_slot.load().provider);

    let agent_loop = AgentLoop::new(
        seed,
        resumed,
        LoopEnds {
            shared_history: Arc::clone(&shared_history),
            agent_tx: agent_tx.clone(),
            answer_rx,
            queue: Arc::new(queue_rx),
            notify_rx,
            cancels: Arc::clone(&cancels),
            mailbox: mailbox.clone(),
            subagent_cancels: Arc::clone(&subagent_cancels),
        },
        lua_handle,
        Arc::clone(&deps.host_prompt),
        usage,
    );
    let task = AbortOnDropHandle::new(tokio::spawn(async move {
        // A loop respawned after a login runs on the new credentials from
        // its first request on.
        if reload_auth && let Err(e) = provider.reload_auth().await {
            warn!(error = %e, "failed to reload auth, continuing with existing credentials");
        }
        agent_loop.run().await;
    }));

    AgentHandles {
        agent_rx,
        agent_tx,
        answer_tx,
        history: shared_history,
        deps,
        queue: queue_tx,
        cancels,
        subagent_cancels,
        mailbox,
        task,
    }
}

#[cfg(test)]
mod tests {
    mod background_e2e;

    use std::panic::panic_any;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Instant;

    use maki_agent::live_session::BACKGROUND_PLAN_WRITE_DENIED;
    use maki_agent::{AgentEvent, AgentInput, AgentMode, AgentSeed, InputSource};
    use maki_config::PermissionsConfig;
    use maki_config::project::{self, TrustMode};
    use maki_lua::test_support::{runtime, wait_next};
    use maki_providers::provider::{BoxFuture, Provider};
    use maki_providers::{
        AgentError, Model, ModelInfo, ProviderEvent, RequestOptions, StreamResponse, TaskEnd,
        ThinkingConfig,
    };
    use test_case::test_case;
    use tokio::sync::Mutex as AsyncMutex;
    use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
    use tokio::sync::oneshot;
    use tokio::task::yield_now;

    use super::shared_queue::{QueueItem, QueuedInput};
    use super::*;
    use crate::app::Mode;
    use crate::app::tests::enter_runtime;
    use crate::components::Action;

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
    const RESULT_TEXT: &str = "the build passed";
    const LOST_ID: &str = "toolu_lost_on_exit";
    const AGENT_PANIC: &str = "agent loop panicked";
    const START_PROJECT: &str = "/tmp/start-project";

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

    fn test_deps() -> AgentDeps {
        AgentDeps {
            mcp_handle: None,
            mcp_config_errors: McpConfigErrors::new(PathBuf::new()),
            timeouts: Timeouts::default(),
            model_policy: Arc::new(ModelPolicy::default()),
            host_prompt: Arc::default(),
            usage: None,
        }
    }

    fn spawn_on(
        model_slot: &Arc<ArcSwap<ModelSlot>>,
        initial_history: Vec<Message>,
    ) -> AgentHandles {
        spawn_with_deps(model_slot, initial_history, test_deps())
    }

    fn spawn_with_deps(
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

    /// A session loaded into a tab bills its rounds to the project the session
    /// is in, not the project the tab was opened in. `apply_to_app` reseeds the
    /// shared cwd cell from the session the tab now holds.
    #[test]
    fn a_loaded_session_reseeds_the_usage_cwd_cell() {
        let _runtime = enter_runtime();
        let (provider, _reported) = recorder();
        let cell = Arc::new(ArcSwap::from_pointee(START_PROJECT.to_owned()));
        let handles = spawn_with_deps(
            &Arc::new(ArcSwap::new(slot(MODEL_A, &provider))),
            Vec::new(),
            AgentDeps {
                usage: Some(UsageSite {
                    sessions_dir: PathBuf::from("/tmp"),
                    cwd: Arc::clone(&cell),
                }),
                ..test_deps()
            },
        );
        let mut app = crate::app::tests::test_app();
        handles.apply_to_app(&mut app);
        let billed_in = cell.load();
        assert_eq!(billed_in.as_str(), app.state.session.cwd.as_str());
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

    /// What a `/reload` does to the run of a result that came in as the loop still
    /// started up: the loop ends with that run in its queue. The mailbox is all
    /// the next generation gets, so the result has to be in there.
    #[test]
    fn a_loop_cut_before_a_woken_run_leaves_the_result_in_the_mailbox() {
        let _runtime = enter_runtime();
        let (open_auth, auth_gate) = unbounded_channel::<()>();
        let (mut handles, model_slot) = stub_spawn_on(
            StubProvider {
                auth_gate: Some(AsyncMutex::new(auth_gate)),
            },
            Vec::new(),
        );
        let mut app = crate::app::tests::test_app();
        respawn(&mut handles, &model_slot, &mut app);
        let mailbox = handles.mailbox().clone();
        SessionMailbox::notify(mailbox.session_id(), RESULT_TEXT.into(), None, true).unwrap();

        for action in app.start_woken_run() {
            let Action::SendMessage(input) = action else {
                continue;
            };
            handles.queue.push(QueueItem::Message(QueuedInput {
                text: String::new(),
                input: *input,
                run_id: app.run_id,
                displayed: true,
            }));
        }
        assert_eq!(handles.queue.len(), 1);
        handles.cancel_all();
        app.give_back_wake();
        drop(open_auth);
        runtime().block_on(join_all(vec![handles.into_task()], LONG_TIMEOUT));

        assert!(mailbox.claim_wake());
        let left = mailbox.drain();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].first_text_content(), Some(RESULT_TEXT));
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
