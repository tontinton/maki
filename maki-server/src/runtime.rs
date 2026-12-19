//! One session, driven the same way under every frontend. The frontend hands
//! over plain policy data, and the runtime turns it into background, ask and
//! tool behaviour. The runtime also reads the session's events to their end,
//! tells the plugins about each one, and owns how the session ends.

use std::future::Future;
use std::panic;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use maki_agent::headless::{
    self, AttachedHandle, AttachedParams, BackgroundMode as AgentBackground, Canceller, Connector,
    InteractiveHandle, InteractiveParams, SessionClosed, SessionInput, SessionSetup, SessionStop,
};
use maki_agent::permissions::PermissionManager;
use maki_agent::session::SessionTrack;
use maki_agent::tools::QUESTION_TOOL_NAME;
use maki_agent::{
    AgentMode, CancelToken, CancelTrigger, Envelope, InputId, RunLedger, RunTracker,
    SessionEndReason, SessionEvents,
};
use maki_protocol::{Attendance, BackgroundMode, Policy, QuestionMode};
use maki_providers::model::Model;
use maki_storage::id::SessionRef;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::warn;

use crate::lua::{LuaHost, LuaSession};

/// How long a closed session's run may take to wind down before it is
/// aborted. Some awaits ignore the stop, see [`headless::await_stopped`].
const CLOSE_GRACE: Duration = Duration::from_secs(5);

pub struct RuntimeParams {
    pub setup: SessionSetup,
    pub policy: Policy,
    /// How the asks of this session's runs are answered. One driver opens
    /// and prompts the session, so its attendance is the session's.
    pub attendance: Attendance,
    /// The mode the session opens in, which plugins read until a switch.
    pub mode: AgentMode,
    /// `None` runs the session without plugins hearing of it.
    pub lua: Option<LuaHost>,
}

/// The shim the print, SDK and ACP frontends drive the session through until
/// WP7 and WP8 move them onto commands. It forwards only what they use, so
/// none of them can go around what the runtime owns.
pub struct SessionRuntime {
    handle: InteractiveHandle,
    /// Stops the session on close. The stop the frontend handed in
    /// [`SessionSetup::stop`] still stops it too.
    stop: SessionStop,
    /// The newest input whose run ended, published by the reader.
    answered: watch::Receiver<InputId>,
    /// The runtime reads the events itself, so plugins hear every one and
    /// no send from the agent fails, even once a frontend stopped reading.
    reader: JoinHandle<()>,
    lua: Option<LuaSession>,
}

/// The session's events, each passed on after the plugins heard of it.
/// Dropping this does not stop the session.
pub struct RuntimeEvents(UnboundedReceiver<Envelope>);

impl SessionRuntime {
    pub async fn spawn(params: RuntimeParams) -> (Self, RuntimeEvents) {
        Self::spawn_with(params, None).await
    }

    /// [`Self::spawn`], with the session's models talking to what
    /// {connector} hands out.
    pub async fn spawn_with(
        params: RuntimeParams,
        connector: Option<Arc<dyn Connector>>,
    ) -> (Self, RuntimeEvents) {
        let RuntimeParams {
            mut setup,
            policy,
            attendance,
            mode,
            lua,
        } = params;
        // Before the session starts, so the snapshot is installed ahead of
        // every event it folds.
        let lua = lua.map(|host| {
            host.open(
                setup.resumed.id.clone(),
                setup.initial_wd.to_string_lossy().into_owned(),
                setup.model.spec(),
                &mode,
            )
        });
        let (stop, token) = SessionStop::under(&setup.stop, setup.resumed.id.id());
        setup.stop = token;
        let (handle, events) = headless::spawn_interactive(InteractiveParams {
            excluded_tools: excluded_tools(&policy),
            unattended: matches!(attendance, Attendance::Unattended | Attendance::Unknown(_)),
            background: agent_background(&policy.background),
            setup,
            connector,
        })
        .await;
        let (reader, answered, events) = Reader::spawn(events, lua.clone());
        (
            Self {
                handle,
                stop,
                answered,
                reader,
                lua,
            },
            events,
        )
    }

    /// For test fixtures that build the session by hand. Nothing reads its
    /// events, plugins on {lua} hear only that it ended, and [`Self::finish`]
    /// ends its input at once.
    pub fn fixture(handle: InteractiveHandle, lua: Option<&LuaHost>) -> Self {
        Self {
            stop: SessionStop::under(&CancelToken::none(), handle.session_id.id()).0,
            answered: watch::channel(0).1,
            reader: tokio::spawn(async {}),
            lua: lua.map(|host| {
                host.open(
                    handle.session_id.clone(),
                    String::new(),
                    String::new(),
                    &AgentMode::Build,
                )
            }),
            handle,
        }
    }

    pub fn session_id(&self) -> &SessionRef {
        &self.handle.session_id
    }

    pub fn tool_names(&self) -> &[String] {
        &self.handle.tool_names
    }

    /// What the session spends in this process. Final once it ended.
    pub fn spend(&self) -> &Arc<RunLedger> {
        &self.handle.spend
    }

    pub fn permissions(&self) -> &Arc<PermissionManager> {
        &self.handle.permissions
    }

    /// Where permission answers of the main agent go.
    pub fn answer_tx(&self) -> &UnboundedSender<String> {
        &self.handle.answer_tx
    }

    /// The id the run that answers the input names in its `RunOrigin`.
    pub fn send(&self, input: impl Into<SessionInput>) -> Result<InputId, SessionClosed> {
        self.handle.input_tx.send(input)
    }

    /// See [`headless::Canceller::cancel`].
    pub fn cancel(&self) {
        self.handle.canceller.cancel();
    }

    /// Cancels like [`Self::cancel`], for a host that still cancels runs
    /// after it handed the runtime to [`Self::finish`].
    pub fn canceller(&self) -> Canceller {
        self.handle.canceller.clone()
    }

    /// Whether the run of every input sent so far has ended.
    pub fn idle(&self) -> bool {
        *self.answered.borrow() >= self.handle.input_tx.last_sent()
    }

    /// Takes effect at the next run.
    pub fn switch_model(&self, model: Model) -> Result<(), SessionClosed> {
        self.handle.model_tx.send(model).map_err(|_| SessionClosed)
    }

    /// Plugins read the mode switched to as well.
    pub fn switch_mode(&self, mode: AgentMode) {
        if let Some(lua) = &self.lua {
            lua.switch_mode(&mode);
        }
        self.handle.switch_mode(mode);
    }

    /// Ends the input once the run of the last input sent ended and the
    /// handlers of that ending ran, so a compaction a `TurnEnd` handler
    /// requests still runs. A session whose events ended answers nothing
    /// more, which ends the wait too.
    async fn end_input(&mut self) {
        let last_sent = self.handle.input_tx.last_sent();
        let answered = self
            .answered
            .wait_for(|answered| *answered >= last_sent)
            .await
            .is_ok();
        if answered && let Some(lua) = &self.lua {
            lua.dispatched().await;
        }
        self.handle.input_tx.end();
    }

    /// Waits for a session whose input ended to end, never bounded: one with
    /// work left would drop prompts already queued. Drop the track once
    /// nothing spends any more: that writes the full bill.
    pub async fn shut_down(self, reason: SessionEndReason) -> Option<SessionTrack> {
        let Self {
            handle: InteractiveHandle { task, .. },
            stop,
            reader,
            lua,
            ..
        } = self;
        let track = headless::await_shutdown(task).await;
        drop(stop);
        hear_out(reader, lua, reason).await;
        track
    }

    /// Ends the input once every run it was sent answered, then
    /// [`Self::shut_down`], unless {stop} resolves
    /// first: then the session stops at once, waits at most [`CLOSE_GRACE`]
    /// like [`Self::close`], and plugins hear the reason {stop} gave. A
    /// keep-alive session can wait long for its background work, and a host
    /// still has to be able to close it meanwhile.
    pub async fn finish(
        mut self,
        stop: impl Future<Output = SessionEndReason>,
    ) -> Option<SessionTrack> {
        let mut stop = pin!(stop);
        let stopped = tokio::select! {
            biased;
            reason = &mut stop => Some(reason),
            () = self.end_input() => None,
        };
        let Self {
            handle: InteractiveHandle { task, .. },
            stop: session_stop,
            reader,
            lua,
            ..
        } = self;
        let mut shutdown = Box::pin(headless::await_shutdown(task));
        let reason = match stopped {
            Some(reason) => reason,
            None => tokio::select! {
                biased;
                reason = &mut stop => reason,
                track = &mut shutdown => {
                    drop(session_stop);
                    hear_out(reader, lua, SessionEndReason::Completed).await;
                    return track;
                }
            },
        };
        session_stop.stop();
        let track = match timeout(CLOSE_GRACE, &mut shutdown).await {
            Ok(track) => track,
            Err(_) => {
                warn!(grace = ?CLOSE_GRACE, "stopped session still running, aborting it");
                None
            }
        };
        // Aborts a task that outlived the grace, which ends the stream the
        // reader is still waiting on.
        drop(shutdown);
        hear_out(reader, lua, reason).await;
        track
    }

    /// Stops the session at once, then waits for its run to wind down, at
    /// most [`CLOSE_GRACE`]. Stopped here rather than when the future is
    /// first polled, so a caller can answer its client before it waits.
    pub fn close(
        self,
        reason: SessionEndReason,
    ) -> impl Future<Output = Option<SessionTrack>> + Send + use<> {
        let Self {
            handle: InteractiveHandle { task, .. },
            stop,
            reader,
            lua,
            ..
        } = self;
        stop.stop();
        async move {
            let track = headless::await_stopped(task, CLOSE_GRACE).await;
            hear_out(reader, lua, reason).await;
            track
        }
    }
}

/// A session its frontend still keeps, see [`AttachedParams`]. Plugins hear
/// of it through the frontend, and it speaks on the frontend's own stream.
/// It offers only what such a session takes: the frontend names every run,
/// picks the model through the seed's cell, and hands the mailbox on to its
/// next session, so nothing here switches a model or closes the mailbox.
pub struct AttachedRuntime {
    handle: AttachedHandle,
    /// Dropping it stops the session too.
    stop: CancelTrigger,
}

impl AttachedRuntime {
    /// Stopped by [`AttachedParams::stop`] as well.
    pub fn spawn(params: AttachedParams) -> Self {
        let (stop, token) = params.stop.child();
        let handle = headless::spawn_attached(AttachedParams {
            stop: token,
            ..params
        });
        Self { handle, stop }
    }

    /// Where permission answers of the main agent go.
    pub fn answer_tx(&self) -> &UnboundedSender<String> {
        &self.handle.answer_tx
    }

    /// Cancels by the frontend's run ids, and outlives the runtime.
    pub fn canceller(&self) -> Canceller {
        self.handle.canceller.clone()
    }

    /// Sends {input} as the frontend's run {id}, which names the run that
    /// answers it. Ids never go down, and inputs may share one.
    pub fn send_as(
        &self,
        id: InputId,
        input: impl Into<SessionInput>,
    ) -> Result<(), SessionClosed> {
        self.handle.input_tx.send_as(id, input)
    }

    /// Resolves once the session ended, by its stop or a panic.
    pub async fn ended(&self) {
        self.handle.ended.cancelled().await;
    }

    /// Stops the session, then waits for its run to wind down, never
    /// bounded, like [`SessionRuntime::shut_down`]. A panic in the session
    /// carries on here.
    pub async fn shut_down(self) {
        let Self {
            handle: AttachedHandle { task, .. },
            stop,
        } = self;
        stop.cancel();
        if let Err(e) = task.await
            && e.is_panic()
        {
            panic::resume_unwind(e.into_panic());
        }
    }
}

/// Lets the reader pass on the last events before the session ends for
/// plugins, so a run that a close cut short still fires `TurnEnd` before
/// `SessionEnd`. The reader ends on its own, since the ended session dropped
/// its stream. Ending the session for plugins reaps its jobs and stops its
/// background work.
async fn hear_out(reader: JoinHandle<()>, lua: Option<LuaSession>, reason: SessionEndReason) {
    let _ = reader.await;
    if let Some(lua) = lua {
        lua.end(reason).await;
    }
}

/// The single reader of a session's stream.
struct Reader {
    events: SessionEvents,
    runs: RunTracker,
    lua: Option<LuaSession>,
    answered: watch::Sender<InputId>,
    out: UnboundedSender<Envelope>,
}

impl Reader {
    fn spawn(
        events: SessionEvents,
        lua: Option<LuaSession>,
    ) -> (JoinHandle<()>, watch::Receiver<InputId>, RuntimeEvents) {
        let (answered, answered_rx) = watch::channel(0);
        let (out, out_rx) = unbounded_channel();
        let reader = Self {
            events,
            runs: RunTracker::default(),
            lua,
            answered,
            out,
        };
        (
            tokio::spawn(reader.run()),
            answered_rx,
            RuntimeEvents(out_rx),
        )
    }

    async fn run(mut self) {
        while let Some(envelope) = self.events.next().await {
            self.observe(&envelope);
            // A frontend may stop reading. The session goes on all the same.
            let _ = self.out.send(envelope);
        }
    }

    fn observe(&mut self, envelope: &Envelope) {
        let origin = self.runs.observe(envelope);
        if let Some(lua) = &self.lua {
            lua.observe(envelope, origin);
        }
        if let Some(input) = envelope.answered_input(origin) {
            self.answered.send_replace(input);
        }
    }
}

impl RuntimeEvents {
    /// `None` once the session ended. Cancel-safe.
    pub async fn next(&mut self) -> Option<Envelope> {
        self.0.recv().await
    }
}

/// For test fixtures that feed a bare stream. No plugin hears of it.
impl From<SessionEvents> for RuntimeEvents {
    fn from(events: SessionEvents) -> Self {
        Reader::spawn(events, None).2
    }
}

/// `--background-timeout`: `None` (a zero timeout) blocks every call, and a
/// wait keeps the session up that long for results once the input ends.
pub fn background_after_input(wait: Option<Duration>) -> BackgroundMode {
    wait.map_or(BackgroundMode::Blocking, |wait| BackgroundMode::KeepAlive {
        wait_ms: u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
    })
}

fn agent_background(mode: &BackgroundMode) -> AgentBackground {
    match mode {
        BackgroundMode::Blocking => AgentBackground::Blocking,
        BackgroundMode::Detached => AgentBackground::Detached,
        BackgroundMode::KeepAlive { wait_ms } => {
            AgentBackground::KeepAlive(Duration::from_millis(*wait_ms))
        }
        BackgroundMode::Unknown(mode) => {
            warn!(%mode, "unknown background mode, every call blocks its turn");
            AgentBackground::Blocking
        }
    }
}

fn excluded_tools(policy: &Policy) -> Vec<String> {
    let question =
        (!matches!(policy.questions, QuestionMode::Ask)).then(|| QUESTION_TOOL_NAME.to_owned());
    policy.tools.0.iter().cloned().chain(question).collect()
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};
    use std::sync::{Arc, Once};

    use maki_agent::session::Resumed;
    use maki_agent::tools::test_support::stub_ctx;
    use maki_agent::tools::{LocalTools, ToolRegistry};
    use maki_agent::{
        AgentConfig, AgentEvent, AgentInput, BackgroundNotice, DoneReason, HostPrompt, InputSource,
        PermissionsConfig, RunOrigin, SessionMailbox, TaskEnd, ToolOutput, event_stream,
    };
    use maki_config::SessionDefaults;
    use maki_config::project::{self, TrustMode};
    use maki_config::providers::Protocol;
    use maki_lua::session_snapshot::STATUS_IDLE;
    use maki_lua::test_support::runtime;
    use maki_lua::{EventHandle, PluginHost};
    use maki_protocol::ExcludedTools;
    use maki_providers::model::ModelTier;
    use maki_providers::plugin::{
        self, DeclAuthority, Hook, ProviderDecl, ProviderHooks, Registration,
    };
    use maki_providers::provider::BoxFuture;
    use maki_providers::{AgentError, ModelInfo, Timeouts, TokenUsage};
    use maki_storage::StateDir;
    use maki_storage::id::MakiId;
    use maki_storage::sessions::SessionClaim;
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;

    use super::*;

    const SLUG: &str = "scripted";
    const MODEL_ID: &str = "scripted-model";
    /// Lists its models never, so a session's first run stays in flight
    /// until a stop cancels its wait for the listing.
    const STALLED_SLUG: &str = "stalled";
    const STALLED_MODEL_ID: &str = "stalled-model";
    const PLUGIN_ORIGIN: &str = "https://example.com";
    const PLUGIN_HOST: &str = "example.com";
    /// Every run ends before it would reach the provider.
    const NO_TURNS: u32 = 0;
    /// What `TurnEnd` calls a run that hit [`NO_TURNS`], cancelled or not.
    const MAX_TURNS_REASON: &str = "max_turns";
    const PROMPT: &str = "start the build";
    const TASK_ID: &str = "toolu_bg";
    const NOTICE_BODY: &str = "build finished";
    const LONG_WAIT_MS: u64 = 3_600_000;
    const RUN_ID: u64 = 7;
    const ANSWERED_INPUT: InputId = 3;
    const LISTENER_PLUGIN: &str = "listener";
    const READ_LOG_TOOL: &str = "read_log";
    const LISTENER: &str = r#"
local log = {}
maki.api.create_autocmd("TurnStart", { callback = function()
  log[#log + 1] = "TurnStart"
end })
maki.api.create_autocmd("TurnEnd", { callback = function(ev)
  local session = maki.session.read()
  log[#log + 1] = string.format("TurnEnd:%s:%s:%s", ev.data.reason, session.status,
    tostring(session.id == ev.data.session_id))
end })
maki.api.create_autocmd("SessionEnd", { callback = function(ev)
  log[#log + 1] = "SessionEnd:" .. ev.data.reason
end })
maki.api.register_tool({
  name = "read_log",
  description = "probe",
  schema = { type = "object", properties = {}, additionalProperties = false },
  audiences = { "main" },
  handler = function() return table.concat(log, ";") end,
})
"#;
    const WAKES_AFTER_INPUT_END: &str =
        "a keep-alive session must run a woken turn once its input ended";
    const AGENT_SENDS_ON: &str =
        "a frontend that stopped reading must not fail what the agent sends";

    struct Listing;

    impl Hook<(), Vec<ModelInfo>> for Listing {
        fn call(&self, (): ()) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(ready(Ok(vec![ModelInfo::id_only(MODEL_ID.into())])))
        }
    }

    struct Stalled;

    impl Hook<(), Vec<ModelInfo>> for Stalled {
        fn call(&self, (): ()) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(pending())
        }
    }

    fn registration(
        slug: &str,
        model_id: &str,
        list_models: Arc<dyn Hook<(), Vec<ModelInfo>>>,
    ) -> Registration {
        Registration {
            decl: ProviderDecl {
                slug: slug.into(),
                display_name: slug.into(),
                codec: Some(Protocol::Openai),
                base_url: Some(PLUGIN_ORIGIN.into()),
                net_hosts: vec![PLUGIN_HOST.into()],
                models: vec![
                    serde_json::from_value(json!({
                        "prefixes": [model_id],
                        "tier": ModelTier::Strong,
                    }))
                    .unwrap(),
                ],
                ..ProviderDecl::default()
            },
            hooks: ProviderHooks {
                list_models: Some(list_models),
                ..ProviderHooks::default()
            },
        }
    }

    /// Registered once per process, since a load replaces every provider.
    fn model(slug: &str, model_id: &str) -> Model {
        static REGISTERED: Once = Once::new();
        REGISTERED.call_once(|| {
            plugin::begin_load();
            for registration in [
                registration(SLUG, MODEL_ID, Arc::new(Listing)),
                registration(STALLED_SLUG, STALLED_MODEL_ID, Arc::new(Stalled)),
            ] {
                plugin::register(registration, DeclAuthority::Config, &[]).unwrap();
            }
            plugin::commit_load();
        });
        Model::from_spec(&format!("{slug}/{model_id}")).unwrap()
    }

    fn policy(background: BackgroundMode, questions: QuestionMode) -> Policy {
        Policy {
            background,
            questions,
            tools: ExcludedTools::default(),
        }
    }

    fn params(
        tmp: &TempDir,
        model: Model,
        policy: Policy,
        attendance: Attendance,
        lua: Option<LuaHost>,
    ) -> RuntimeParams {
        let id = MakiId::generate();
        let dir = StateDir::from_path(tmp.path().to_path_buf());
        RuntimeParams {
            setup: SessionSetup {
                model,
                registry: Arc::new(ToolRegistry::new()),
                config: AgentConfig {
                    max_turns: Some(NO_TURNS),
                    ..AgentConfig::default()
                },
                permissions_config: PermissionsConfig::default(),
                timeouts: Timeouts::default(),
                prompt_slots: Arc::default(),
                mcp_handle: None,
                initial_wd: tmp.path().to_path_buf(),
                resumed: Resumed::empty(SessionRef::from(id)),
                claim: SessionClaim::acquire(id, &dir).expect("nothing else holds it"),
                yolo: false,
                host_prompt: HostPrompt::default(),
                defaults: SessionDefaults::default(),
                model_policy: Arc::default(),
                plugin_rules: Arc::default(),
                project_config: project::resolve_noninteractive(tmp.path(), TrustMode::Session)
                    .project_config,
                local_tools: LocalTools::default(),
                stop: CancelToken::none(),
            },
            policy,
            attendance,
            mode: AgentMode::Build,
            lua,
        }
    }

    fn scripted() -> Model {
        model(SLUG, MODEL_ID)
    }

    fn prompt() -> AgentInput {
        AgentInput::from_defaults(
            PROMPT.into(),
            AgentMode::Build,
            Vec::new(),
            SessionDefaults::default(),
            InputSource::Headless,
        )
    }

    fn keep_alive() -> Policy {
        policy(
            BackgroundMode::KeepAlive {
                wait_ms: LONG_WAIT_MS,
            },
            QuestionMode::Excluded,
        )
    }

    fn tracking_a_task(session: &SessionRuntime) -> SessionMailbox {
        let mailbox = SessionMailbox::open(session.session_id().id()).unwrap();
        mailbox.track(TASK_ID);
        mailbox
    }

    /// Settles the tracked task with a result that wakes the model.
    fn wake(mailbox: &SessionMailbox) {
        mailbox.settle(
            TASK_ID,
            Some(BackgroundNotice {
                markdown: false,
                text: NOTICE_BODY.into(),
                display: None,
                wake: true,
                end: TaskEnd::Finished,
            }),
        );
    }

    /// What [`LISTENER`] logs for a run whose `TurnEnd` read its own session.
    fn own_turn_end() -> String {
        format!("TurnEnd:{MAX_TURNS_REASON}:{STATUS_IDLE}:true")
    }

    fn own_turn() -> String {
        format!("TurnStart;{}", own_turn_end())
    }

    async fn run_origins(mut events: RuntimeEvents) -> Vec<RunOrigin> {
        let mut origins = Vec::new();
        while let Some(envelope) = events.next().await {
            if let AgentEvent::RunStarted { origin } = envelope.event
                && envelope.subagent.is_none()
            {
                origins.push(origin);
            }
        }
        origins
    }

    async fn run_started(events: &mut RuntimeEvents) {
        while let Some(envelope) = events.next().await {
            if matches!(envelope.event, AgentEvent::RunStarted { .. }) {
                return;
            }
        }
        panic!("the session ended before its run started");
    }

    /// Runs [`LISTENER`] with no UI to answer a read no session answers, so
    /// such a read fails rather than waits.
    struct Listening {
        /// The VM lives as long as this does.
        _plugins: PluginHost,
        registry: Arc<ToolRegistry>,
        lua: LuaHost,
    }

    fn listening(host: fn(EventHandle) -> LuaHost) -> Listening {
        let registry = Arc::new(ToolRegistry::new());
        let mut plugins = PluginHost::new(Arc::clone(&registry)).unwrap();
        drop(plugins.take_ui_action_rx());
        plugins.load_source(LISTENER_PLUGIN, LISTENER).unwrap();
        Listening {
            lua: host(plugins.event_handle()),
            _plugins: plugins,
            registry,
        }
    }

    async fn read_log(registry: &ToolRegistry) -> String {
        let entry = registry
            .get(READ_LOG_TOOL)
            .expect("the listener registers it");
        let call = entry.tool.parse(&json!({})).expect("takes no input");
        let output = call
            .execute(&stub_ctx(&AgentMode::Build))
            .await
            .output
            .unwrap_or_else(|e| panic!("{READ_LOG_TOOL} failed: {e}"));
        match output {
            ToolOutput::Plain(out) => out.text,
            other => panic!("unexpected output: {other:?}"),
        }
    }

    /// How a frontend ends its session.
    enum Ending {
        /// `-p` and the SDK: the input ends, then the session.
        EndInput,
        /// ACP's close: the run in flight is stopped, which only cancels it.
        Close,
    }

    /// `-p`, SDK and ACP sessions differ only in their policy and in how they
    /// end, so a plugin hears each of them alike. ACP shares its plugin host
    /// and focuses no session, so its `TurnEnd` handler reads its own session
    /// only because the handler runs on that session's behalf. ACP closes
    /// while the run waits on its provider, and the run's `TurnEnd` still
    /// comes before `SessionEnd`.
    #[test_case(
        BackgroundMode::Blocking, QuestionMode::Excluded, Attendance::Unattended, Ending::EndInput ;
        "print"
    )]
    #[test_case(
        BackgroundMode::KeepAlive { wait_ms: LONG_WAIT_MS },
        QuestionMode::Excluded,
        Attendance::Interactive,
        Ending::EndInput ;
        "sdk"
    )]
    #[test_case(
        BackgroundMode::Detached, QuestionMode::Ask, Attendance::Interactive, Ending::Close ;
        "acp"
    )]
    fn plugins_hear_a_session_alike_under_every_frontend(
        background: BackgroundMode,
        questions: QuestionMode,
        attendance: Attendance,
        ending: Ending,
    ) {
        let (host, model, reason): (fn(EventHandle) -> LuaHost, _, _) = match ending {
            Ending::EndInput => (LuaHost::sole, scripted(), SessionEndReason::Completed),
            Ending::Close => (
                LuaHost::shared,
                model(STALLED_SLUG, STALLED_MODEL_ID),
                SessionEndReason::Delete,
            ),
        };
        let Listening {
            _plugins,
            registry,
            lua,
        } = listening(host);
        let tmp = TempDir::new().unwrap();

        let log = runtime().block_on(async {
            let policy = policy(background, questions);
            let (mut session, mut events) =
                SessionRuntime::spawn(params(&tmp, model, policy, attendance, Some(lua))).await;
            session.send(prompt()).unwrap();
            let track = match ending {
                Ending::EndInput => {
                    // Nobody reads them. The runtime hears them out on its own.
                    drop(events);
                    session.end_input().await;
                    session.shut_down(reason).await
                }
                Ending::Close => {
                    run_started(&mut events).await;
                    session.close(reason).await
                }
            };
            drop(track);
            read_log(&registry).await
        });

        assert_eq!(log, format!("{};SessionEnd:{reason}", own_turn()));
    }

    #[test]
    fn sessions_sharing_a_plugin_host_each_read_their_own() {
        let Listening {
            _plugins,
            registry,
            lua,
        } = listening(LuaHost::shared);
        let tmp = TempDir::new().unwrap();

        let log = runtime().block_on(async {
            let open = || {
                let policy = policy(BackgroundMode::Detached, QuestionMode::Ask);
                SessionRuntime::spawn(params(
                    &tmp,
                    scripted(),
                    policy,
                    Attendance::Interactive,
                    Some(lua.clone()),
                ))
            };
            let ((mut first, _first_events), (mut second, _second_events)) =
                tokio::join!(open(), open());
            first.send(prompt()).unwrap();
            second.send(prompt()).unwrap();
            tokio::join!(first.end_input(), second.end_input());
            drop(tokio::join!(
                first.shut_down(SessionEndReason::Completed),
                second.shut_down(SessionEndReason::Completed)
            ));
            read_log(&registry).await
        });

        let turn_ends: Vec<_> = log
            .split(';')
            .filter(|entry| entry.starts_with("TurnEnd"))
            .collect();
        let own = own_turn_end();
        assert_eq!(turn_ends, [own.as_str(), own.as_str()], "{log}");
    }

    #[tokio::test]
    async fn a_keep_alive_policy_wakes_a_turn_once_the_input_ended() {
        let tmp = TempDir::new().unwrap();
        let (mut session, events) = SessionRuntime::spawn(params(
            &tmp,
            scripted(),
            keep_alive(),
            Attendance::Unattended,
            None,
        ))
        .await;
        let mailbox = tracking_a_task(&session);
        session.send(prompt()).unwrap();

        let ending = async {
            session.end_input().await;
            wake(&mailbox);
        };
        let ((), origins) = tokio::join!(ending, run_origins(events));

        assert!(
            matches!(
                origins.as_slice(),
                [RunOrigin::Prompt { .. }, RunOrigin::Woken { .. }]
            ),
            "{WAKES_AFTER_INPUT_END}: {origins:?}"
        );
    }

    /// `-p` stops reading at the first error, a subagent's too. The session
    /// must go on rather than fail its next send: the turn a result wakes
    /// once the input ended still runs, and plugins hear all of it.
    #[test]
    fn a_frontend_that_stops_reading_leaves_the_session_running() {
        let Listening {
            _plugins,
            registry,
            lua,
        } = listening(LuaHost::sole);
        let tmp = TempDir::new().unwrap();

        let log = runtime().block_on(async {
            let (mut session, events) = SessionRuntime::spawn(params(
                &tmp,
                scripted(),
                keep_alive(),
                Attendance::Unattended,
                Some(lua),
            ))
            .await;
            let mailbox = tracking_a_task(&session);
            session.send(prompt()).unwrap();
            drop(events);
            session.end_input().await;
            wake(&mailbox);
            drop(session.shut_down(SessionEndReason::Completed).await);
            read_log(&registry).await
        });

        let turn = own_turn();
        assert_eq!(
            log,
            format!("{turn};{turn};SessionEnd:{}", SessionEndReason::Completed),
            "{AGENT_SENDS_ON}"
        );
    }

    /// The input ends on this, so only a run that answers host input
    /// publishes it, and only once it ended.
    #[test_case(RunOrigin::Prompt { input: ANSWERED_INPUT, text: String::new() }, ANSWERED_INPUT ; "prompt")]
    #[test_case(RunOrigin::Compact { input: ANSWERED_INPUT }, ANSWERED_INPUT ; "host_compact")]
    #[test_case(RunOrigin::Woken { text: String::new() }, 0 ; "woken")]
    #[test_case(RunOrigin::Requested, 0 ; "requested")]
    fn a_run_ending_publishes_the_input_it_answered(origin: RunOrigin, expected: InputId) {
        let (_guard, events) = event_stream();
        let (answered, answered_rx) = watch::channel(0);
        let mut reader = Reader {
            events,
            runs: RunTracker::default(),
            lua: None,
            answered,
            out: unbounded_channel().0,
        };
        let run = |event| Envelope {
            event,
            subagent: None,
            run_id: RUN_ID,
        };

        reader.observe(&run(AgentEvent::RunStarted { origin }));
        assert_eq!(*answered_rx.borrow(), 0);

        reader.observe(&run(AgentEvent::Done {
            usage: TokenUsage::default(),
            cost: None,
            list_cost: None,
            context_size: 0,
            context_window: 0,
            num_turns: 0,
            reason: DoneReason::EndTurn,
        }));
        assert_eq!(*answered_rx.borrow(), expected);
    }
}
