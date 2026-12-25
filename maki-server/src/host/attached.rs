//! Sessions an in-process frontend still keeps in part: the TUI, until WP15
//! moves the rest onto the host. The host builds what they run on from one
//! stack, so the frontend changes models and settings with commands, and
//! never builds a provider or starts a process itself.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use maki_agent::headless::{AttachedParams, Connector, PromptSlots};
use maki_agent::mcp;
use maki_agent::mcp::oauth::{self, Interaction};
use maki_agent::permissions::PermissionManager;
use maki_agent::session::StoredSession;
use maki_agent::user_shell::{self, ShellEvent};
use maki_agent::{
    AgentConfig, AgentMode, AgentSeed, CallIds, CancelToken, Envelope, EventSender,
    EventStreamGuard, History, HostPrompt, InputId, McpCommand, McpHandle, McpServerStatus,
    McpSnapshotReader, SessionDefaults, SessionMailbox, SharedMessages, ToolOutputLines,
};
use maki_config::ModelPolicy;
use maki_protocol::{Mode, ProjectAnswers, SessionConfig, SessionId, Subscriber, Subscription};
use maki_providers::model::Model;
use maki_providers::models_cache::{ModelList, fetch_all_models_cached};
use maki_providers::provider::{Provider, provider_for_slug};
use maki_providers::{ContextGauge, Message, Timeouts};
use maki_storage::frame::StoredFrame;
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::sessions::StoredThinking;
use maki_storage::{StateDir, blocking};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::driver::{Driver, Opening};
use super::lists::Lists;
use super::paths::{Plans, named_plan};
use super::{
    HostParams, Hosted, LocalHost, LocalSession, Registration, agent_mode, chat_options,
    opened_history, usage_log, with_plan_file,
};
use crate::persist::{Recorder, StorageWriter};
use crate::runtime::SessionRuntime;
use crate::services::commands::SessionCommands;
#[cfg(any(test, feature = "testing"))]
use crate::testing::Shadow;

/// What every session a frontend attaches runs on, built once from the
/// process's config.
pub struct AttachedStack {
    pub config: AgentConfig,
    pub tool_output_lines: ToolOutputLines,
    /// Each session a tab takes gets a fork, so its rules stay its own.
    pub permissions: Arc<PermissionManager>,
    /// One set of servers for every session, which the host stops.
    pub mcp: Option<McpHandle>,
    pub timeouts: Timeouts,
    pub model_policy: Arc<ModelPolicy>,
    /// Main agent only, so it stays off the seed, which subagents see.
    pub host_prompt: HostPrompt,
}

/// The frontend's ends of a session it attaches: what it renders from and
/// saves, under the claim the tab holds.
pub struct AttachRequest {
    pub session: SessionRef,
    /// What the session starts on, as the frontend shows it.
    pub model: Model,
    /// The settings the frontend starts the session with. `model` names
    /// [`Self::model`].
    pub config: SessionConfig,
    /// The session's own. The tab shows and changes them too, until WP15 moves the
    /// session rules onto the host.
    pub permissions: Arc<PermissionManager>,
    /// What the session's models connect through, `None` for the providers
    /// the process registered.
    pub connector: Option<Arc<dyn Connector>>,
    pub mailbox: SessionMailbox,
    /// The session `transcript` came out of, with the receipts the last process
    /// left unanswered. `None` for one nothing was stored for.
    pub stored: Option<Arc<StoredSession>>,
    /// What the session starts from, and the prefix it was sent under.
    pub transcript: Vec<Message>,
    pub frame: Option<Arc<StoredFrame>>,
    /// See [`CallIds::stored`].
    pub call_ids: CallIds,
    /// Where the frontend reads the transcript, published before
    /// [`AttachingHost::attach`] returns.
    pub mirror: SharedMessages,
    pub gauge: ContextGauge,
    /// See [`AttachedParams::events`].
    pub events: UnboundedSender<Envelope>,
    pub answer_tx: UnboundedSender<String>,
    pub answers: UnboundedReceiver<String>,
    pub prompt_slots: PromptSlots,
    /// See [`AttachedParams::runs_from`].
    pub runs_from: InputId,
    pub stop: CancelToken,
    pub cwd: PathBuf,
    /// The project the session's rounds are billed in. The host changes it with
    /// the session's folder, and so does the frontend as its user moves on.
    pub usage_cwd: Arc<ArcSwap<String>>,
    pub title: Option<String>,
    pub subscriber: Subscriber,
}

/// The frontend's hold on a session it attached. It is the session's first
/// subscriber, so `events` misses nothing.
pub struct Attached {
    pub session: LocalSession,
    pub events: Subscription,
    /// Where the frontend hands the host a copy of every event the session
    /// speaks on the frontend's stream, see [`Envelope::duplicate`]. Dropping
    /// it ends the session's events, so the frontend drops it once the
    /// session's last word came through, see [`AttachedParams::runs_from`].
    pub feed: EventStreamGuard,
}

/// A host its frontend attaches sessions to, with the stack they run on.
pub struct AttachingHost {
    host: LocalHost,
    stack: AttachedStack,
    /// Signs in to the MCP servers that ask for it, once they are up.
    _mcp_logins: Option<AbortOnDrop>,
    #[cfg(any(test, feature = "testing"))]
    shadow: Option<Arc<Shadow>>,
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl AttachingHost {
    /// Spawns the host's tasks, so it needs a runtime.
    pub fn new(params: HostParams, stack: AttachedStack) -> Self {
        let mcp_logins = stack
            .mcp
            .clone()
            .map(|mcp| AbortOnDrop(tokio::spawn(authenticate_mcp(mcp))));
        Self {
            host: LocalHost::new(params),
            stack,
            _mcp_logins: mcp_logins,
            #[cfg(any(test, feature = "testing"))]
            shadow: None,
        }
    }

    /// Hosts a session its frontend runs in process, on the host's stack
    /// and the frontend's mirror, mailbox and stream. The host connects
    /// its model, queues, batches, steers, dispatches and cancels its runs
    /// and routes its asks. Under an id already live here, the new session
    /// takes the id over, as a frontend reopening it ends the old one.
    ///
    /// The history names the messages stored before ids were kept as a
    /// reopen does, and tells the host every change, so the host's
    /// transcript is the agent's and a cursor into it holds.
    pub fn attach(&self, request: AttachRequest) -> Attached {
        // Its frontend still starts the runs its results wake.
        self.attach_with(request, false)
    }

    fn attach_with(&self, request: AttachRequest, wakes: bool) -> Attached {
        let AttachRequest {
            session: session_ref,
            model,
            config,
            permissions,
            connector,
            mailbox,
            stored,
            transcript,
            frame,
            call_ids,
            mirror,
            gauge,
            events,
            answer_tx,
            answers,
            prompt_slots,
            runs_from,
            stop,
            cwd,
            usage_cwd,
            title,
            subscriber,
        } = request;
        // Ahead of the first run, which reads them, and of whoever asks the mailbox
        // what is owed.
        if let Some(stored) = &stored {
            mailbox.restore_lost(&stored.meta.pending_background, &transcript);
        }
        let host = &self.host;
        let stack = &self.stack;
        let session = SessionId(session_ref.to_string());
        let project_answers = if permissions.project_is_trusted() {
            ProjectAnswers::Saved
        } else {
            ProjectAnswers::SessionOnly
        };
        let (mode, start_mode) = start_mode(config.mode, &host.params.storage);
        let defaults = SessionDefaults {
            fast: config.fast,
            workflow: config.workflow,
            thinking: config
                .thinking
                .as_deref()
                .and_then(|setting| StoredThinking::parse_setting(setting).ok()),
        };
        let context_window = model.context_window;
        #[cfg(any(test, feature = "testing"))]
        let started_on = model.clone();
        let history = History::new(opened_history(transcript, session_ref.id()))
            .with_call_ids(call_ids)
            .with_frame(frame)
            .with_mirror(Arc::clone(&mirror))
            .reporting_to(EventSender::new(events.clone(), runs_from));
        let prefix = history.as_slice().to_vec();
        let (id, cell) = (session_ref.id(), Arc::clone(&usage_cwd));
        let usage = usage_log(&host.params.storage, id, cell);
        let (runtime, events, feed) = SessionRuntime::attach(AttachedParams {
            session_id: session_ref,
            model,
            connector,
            context_cap: config.context_window,
            config: stack.config.clone(),
            tool_output_lines: stack.tool_output_lines,
            permissions,
            mcp: stack.mcp.clone(),
            timeouts: stack.timeouts,
            model_policy: Arc::clone(&stack.model_policy),
            chat: (chat_options(&defaults), start_mode),
            mailbox,
            history,
            transcript: mirror,
            gauge,
            events,
            answer_tx,
            answers,
            host_prompt: stack.host_prompt.clone(),
            prompt_slots,
            runs_from,
            stop,
            usage: Some(usage),
        });
        #[cfg(any(test, feature = "testing"))]
        let recorder = match &self.shadow {
            Some(shadow) => shadow.open(stored, started_on, cwd.clone(), &runtime),
            None => Recorder::default(),
        };
        #[cfg(not(any(test, feature = "testing")))]
        let recorder = Recorder::default();
        let steering = runtime.steering();
        let start_plan = named_plan(&mode).map(Path::to_path_buf);
        let plans = Plans::new(host.params.storage.clone(), start_plan);
        let opening = Opening {
            session: session.clone(),
            cwd: cwd.clone(),
            model: config.model,
            mode,
            defaults,
            configured: None,
            is_thinking_picked: false,
            commands: SessionCommands::new(Arc::from([]), McpSnapshotReader::empty()),
            mcp: stack.mcp.clone(),
            // The frontend read the config files, and shows what is wrong there.
            lists: Lists::new(host.params.models.clone(), stack.mcp.clone(), None),
            storage: host.params.storage.clone(),
            usage_cwd: Some(usage_cwd),
            history: prefix,
            title,
            context_window,
            context_cap: config.context_window,
            carried: None,
            project_answers,
            trust: None,
            settings: host.params.settings.clone(),
            lua: None,
            plugin_ui: None,
            wakes,
            recorder,
            writer: None,
        };
        // Its frontend answers questions on its own until asks are commands.
        let (_, raised) = unbounded_channel();
        let (requests, inbox) = unbounded_channel();
        let registration = Registration {
            registry: Arc::downgrade(&host.registry),
            requests: requests.downgrade(),
        };
        let hosted = Hosted {
            cwd,
            history_cwd: None,
            requests: requests.clone(),
            model_policy: Arc::clone(&stack.model_policy),
            plans: Arc::clone(&plans),
            sends: Arc::default(),
        };
        let info = host.session_info(session.clone(), &hosted);
        host.registry.sessions().insert(session, hosted);
        let mut driver = Driver::new(opening, runtime, events, raised, inbox, registration);
        let subscription = driver.subscribe(subscriber.clone(), None, None);
        tokio::spawn(driver.run());
        Attached {
            session: LocalSession {
                info,
                subscriber,
                subscription: Mutex::new(subscription.id.clone()),
                requests,
                steering,
                model_policy: Arc::clone(&stack.model_policy),
                plans,
            },
            events: subscription,
            feed,
        }
    }

    /// From here on the host writes and deletes through the frontend's writer, so
    /// both use the one slot a session has there, and what fails is told in the
    /// frontend and not on stderr. The host only borrows it, so the frontend can
    /// still shut it down.
    pub fn save_through(&self, writer: &Arc<StorageWriter>) {
        self.host.save_through(writer);
    }

    /// Each session attached from here on has its recorder run for real, beside the
    /// frontend that still saves it. Only a test asks for that.
    #[cfg(any(test, feature = "testing"))]
    pub fn shadow_in(&mut self, shadow: &Arc<Shadow>) {
        self.shadow = Some(Arc::clone(shadow));
    }

    /// Where another client reaches the sessions attached here.
    #[cfg(any(test, feature = "testing"))]
    pub fn api(&self) -> &LocalHost {
        &self.host
    }

    /// A new tab's own permissions, as the process started them.
    pub fn permissions(&self) -> Arc<PermissionManager> {
        Arc::new(self.stack.permissions.fork())
    }

    pub fn model_policy(&self) -> &Arc<ModelPolicy> {
        &self.stack.model_policy
    }

    /// The catalog a model picker lists, under the host's model policy: the
    /// cached one first, then each time a provider answers, with a warning
    /// for one that could not list its models.
    pub async fn fetch_models(&self, on_update: impl FnMut(ModelList, Option<String>)) {
        fetch_all_models_cached(&self.stack.model_policy, on_update).await;
    }

    pub fn mcp_reader(&self) -> McpSnapshotReader {
        self.stack
            .mcp
            .as_ref()
            .map_or_else(McpSnapshotReader::empty, McpHandle::reader)
    }

    /// Kills the servers' process groups at once, so a quit never waits on
    /// one that hangs. [`Self::shutdown_mcp`] then reaps them.
    pub fn kill_mcp(&self) {
        if let Some(mcp) = &self.stack.mcp {
            mcp::kill_process_groups(&mcp.reader().load().pids);
        }
    }

    pub async fn shutdown_mcp(&self) {
        if let Some(mcp) = &self.stack.mcp {
            mcp.shutdown().await;
        }
    }

    /// Runs a command the user typed with `!`, under the process's shell
    /// settings, reporting on `events`.
    pub fn shell(
        &self,
        command: String,
        id: String,
        visible: bool,
        events: UnboundedSender<ShellEvent>,
        cancel: CancelToken,
    ) {
        user_shell::spawn(
            command,
            id,
            visible,
            events,
            cancel,
            self.stack.config.clone(),
        );
    }

    /// The provider a live session runs `slug` on, so a quota read after a
    /// failover reaches the instance that is signed in, else a fresh one.
    pub async fn provider(&self, slug: &str) -> Result<Arc<dyn Provider>, String> {
        let live: Vec<SessionId> = self.host.registry.sessions().keys().cloned().collect();
        let running = live
            .iter()
            .filter_map(|session| session.0.parse::<MakiId>().ok())
            .filter_map(AgentSeed::live)
            .map(|seed| seed.model_slot.load_full())
            .find(|slot| *slot.model.provider == *slug);
        if let Some(slot) = running {
            return Ok(Arc::clone(&slot.provider));
        }
        let lookup = slug.to_owned();
        let timeouts = self.stack.timeouts;
        blocking(move || provider_for_slug(&lookup, timeouts))
            .await
            .map(Arc::from)
            .map_err(|e| e.user_message())
    }
}

/// A plan mode the frontend left unnamed gets a fresh file, and a mode this
/// host cannot run starts the session in build mode.
fn start_mode(mode: Mode, storage: &StateDir) -> (Mode, AgentMode) {
    with_plan_file(mode, storage)
        .and_then(|mode| Ok((agent_mode(&mode)?, mode)))
        .map_or((Mode::Build, AgentMode::Build), |(agent, mode)| {
            (mode, agent)
        })
}

/// Logs in to the servers that need it once MCP is up, in the background.
async fn authenticate_mcp(mcp: McpHandle) {
    mcp.ready().await;
    let snapshot = mcp.reader().load().clone();
    for info in snapshot.infos.iter() {
        let McpServerStatus::NeedsAuth { ref url } = info.status else {
            continue;
        };
        let Some(ref server_url) = info.url else {
            continue;
        };
        let handle = mcp.clone();
        let server_name = info.name.clone();
        let server_url = server_url.clone();
        let www_auth = url.clone();
        let oauth_config = info.oauth.clone();
        let ca_file = info.ca_file.clone();
        tokio::spawn(async move {
            let storage = match StateDir::resolve() {
                Ok(s) => s,
                Err(e) => {
                    warn!(server = %server_name, error = %e, "cannot resolve storage for OAuth");
                    return;
                }
            };
            if let Err(e) = oauth::authenticate(
                &server_name,
                &server_url,
                www_auth.as_deref(),
                &storage,
                Interaction::Background,
                oauth_config,
                ca_file.as_deref(),
            )
            .await
            {
                warn!(server = %server_name, error = %e, "background OAuth failed");
                return;
            }
            handle.send(McpCommand::Reconnect {
                server: server_name.clone(),
            });
            info!(server = %server_name, "MCP server authenticated via OAuth");
        });
    }
}

#[cfg(test)]
mod tests {
    use std::mem;
    use std::time::Duration;

    use futures::StreamExt;
    use maki_agent::headless::no_prompt_slots;
    use maki_agent::permissions::PermissionCheck;
    use maki_agent::{
        AgentEvent, AgentInput, CancelTrigger, HistorySnapshot, InputSource, PermissionsConfig,
    };
    use maki_config::ToolKey;
    use maki_config::project::{self, TrustMode};
    use maki_protocol::{
        ApiError, AskKinds, Attendance, ClientInfo, ClientKind, Command, CommandAck, CommandKey,
        ConfigChange, PromptInput, QueueItemId, RejectCode, RunCause, SessionApi, SessionEvent,
        SessionView, SubscribeRequest, UiSupport, feature,
    };
    use maki_providers::ThinkingConfig;
    use maki_storage::sessions::SESSIONS_DIR;
    use maki_storage::usage::usage_scan;
    use tempfile::TempDir;
    use tokio::time::sleep;

    use super::super::{LocalInput, LocalPost, LocalWork};
    use super::*;
    use crate::testing::{ScriptedProvider, Turn};

    const FIRST: &str = "k-1";
    const SECOND: &str = "k-2";
    const REPLY: &str = "done";
    const CLIENT: &str = "attached-tests";
    const PLAN: &str = "plan.md";
    const WRITE: &str = "write";
    const ELSEWHERE: &str = "elsewhere";
    const NO_GRANT: &str = "a folder the session moved to must still ask for a write";
    const ONE_STEP: &str = "prompts posted together must reach the host as one request";
    const ONLY_BORROWED: &str = "a frontend must still be able to shut its writer down";
    /// The paused clock moves on only once nothing else can.
    const A_WHILE: Duration = Duration::from_secs(1);
    const ONCE: &str = "a round is billed once, where the session was by then";
    const TAKEN_BY_THE_OLD: &str = "a host that lets go of its session starts no more runs";
    const UNBILLED: &str = "the end must name what the runs spent";

    struct Rig {
        host: AttachingHost,
        attached: Attached,
        /// The frontend's stream, which it hands back to the host.
        spoken: UnboundedReceiver<Envelope>,
        permissions: Arc<PermissionManager>,
        usage_cwd: Arc<ArcSwap<String>>,
        teardown: CancelTrigger,
        id: MakiId,
        state: TempDir,
    }

    fn subscriber() -> Subscriber {
        Subscriber {
            attendance: Attendance::Interactive,
            asks: AskKinds::default(),
            ui: UiSupport::default(),
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        }
    }

    /// The frontend's own ends of the session it attaches.
    struct Ends {
        spoken: UnboundedReceiver<Envelope>,
        teardown: CancelTrigger,
    }

    fn request(
        id: MakiId,
        script: Vec<Turn>,
        permissions: &Arc<PermissionManager>,
        usage_cwd: &Arc<ArcSwap<String>>,
    ) -> (AttachRequest, Ends) {
        let (events, spoken) = unbounded_channel();
        let (answer_tx, answers) = unbounded_channel();
        let (teardown, stop) = CancelToken::new();
        let model = ScriptedProvider::model();
        let request = AttachRequest {
            session: SessionRef::from(id),
            config: SessionConfig {
                model: model.spec(),
                mode: Mode::Build,
                thinking: None,
                fast: false,
                yolo: false,
                workflow: false,
                context_window: None,
            },
            model,
            permissions: Arc::clone(permissions),
            connector: Some(Arc::new(ScriptedProvider::new(script))),
            mailbox: SessionMailbox::register(id),
            stored: None,
            transcript: Vec::new(),
            frame: None,
            call_ids: CallIds::default(),
            mirror: Arc::new(ArcSwap::from_pointee(HistorySnapshot::default())),
            gauge: ContextGauge::restored(0),
            events,
            answer_tx,
            answers,
            prompt_slots: no_prompt_slots(),
            runs_from: 1,
            stop,
            cwd: PathBuf::from(&**usage_cwd.load()),
            usage_cwd: Arc::clone(usage_cwd),
            title: None,
            subscriber: subscriber(),
        };
        (request, Ends { spoken, teardown })
    }

    fn rig(script: Vec<Turn>) -> Rig {
        rig_that(script, false)
    }

    fn rig_that(script: Vec<Turn>, wakes: bool) -> Rig {
        let state = TempDir::new().unwrap();
        let cwd = state.path().to_path_buf();
        let permissions = Arc::new(PermissionManager::new(
            PermissionsConfig::default(),
            cwd.clone(),
            project::resolve_noninteractive(&cwd, TrustMode::Session).project_config,
            Arc::default(),
        ));
        let stack = AttachedStack {
            config: AgentConfig::default(),
            tool_output_lines: ToolOutputLines::default(),
            permissions: Arc::clone(&permissions),
            mcp: None,
            timeouts: Timeouts::default(),
            model_policy: Arc::default(),
            host_prompt: HostPrompt::default(),
        };
        let storage = StateDir::from_path(cwd.clone());
        let host = AttachingHost::new(HostParams::attached(storage), stack);
        let id = MakiId::generate();
        let usage_cwd = Arc::new(ArcSwap::from_pointee(cwd.to_string_lossy().into_owned()));
        let (request, Ends { spoken, teardown }) = request(id, script, &permissions, &usage_cwd);
        let attached = host.attach_with(request, wakes);
        Rig {
            host,
            attached,
            spoken,
            permissions,
            usage_cwd,
            teardown,
            id,
            state,
        }
    }

    /// Hands back what the session speaks on its frontend's stream, and stops the
    /// session with its first run if it gets the `teardown`.
    async fn pass_on(
        mut spoken: UnboundedReceiver<Envelope>,
        feed: EventStreamGuard,
        mut teardown: Option<CancelTrigger>,
    ) {
        while let Some(envelope) = spoken.recv().await {
            let is_last = matches!(envelope.event, AgentEvent::StreamClosed);
            if matches!(envelope.event, AgentEvent::Done { .. }) {
                drop(teardown.take());
            }
            let _ = feed.sender(envelope.run_id).send_envelope(envelope);
            if is_last {
                return;
            }
        }
    }

    /// Folds what the session tells until its root run ends.
    async fn run_ended(events: &mut Subscription, view: &mut SessionView) {
        loop {
            let told = events.events.next().await.unwrap();
            view.apply(&told);
            if matches!(told.event, SessionEvent::RunEnded { .. }) {
                return;
            }
        }
    }

    fn notify(id: MakiId) {
        SessionMailbox::notify(id, REPLY.into(), None, true).unwrap();
    }

    /// Runs named by their inputs end like any other, so the session is idle
    /// after one that no client sent.
    #[tokio::test(start_paused = true)]
    async fn a_woken_run_leaves_a_tab_idle() {
        let rig = rig_that(vec![Turn::Text(REPLY), Turn::Text(REPLY)], true);
        let Attached {
            session,
            mut events,
            feed,
        } = rig.attached;
        tokio::spawn(pass_on(rig.spoken, feed, None));
        let mut view = SessionView::default();

        notify(rig.id);
        run_ended(&mut events, &mut view).await;
        let input = PromptInput {
            text: REPLY.into(),
            images: Vec::new(),
        };
        let command = Command::Prompt { input };
        let sent = session.post(CommandKey(FIRST.into()), command, None);
        sent.await.unwrap();
        run_ended(&mut events, &mut view).await;

        let causes: Vec<&RunCause> = view.root.runs.iter().map(|run| &run.cause).collect();
        let items = vec![QueueItemId(FIRST.into())];
        assert_eq!(causes, [&RunCause::Wake, &RunCause::Prompt { items }]);
        drop(rig.teardown);
    }

    /// Both hosts wait on one mailbox until the old one is gone. The old one goes to
    /// sleep all the same, or the paused clock would never move on.
    #[tokio::test(start_paused = true)]
    async fn a_reload_leaves_the_wake_to_the_new_host() {
        let old = rig_that(Vec::new(), true);
        let mut old_events = old.attached.events;
        tokio::spawn(pass_on(old.spoken, old.attached.feed, None));
        old.attached.session.withdraw();
        notify(old.id);
        sleep(A_WHILE).await;
        let script = vec![Turn::Text(REPLY)];
        let (request, ends) = request(old.id, script, &old.permissions, &old.usage_cwd);
        let new = old.host.attach_with(request, true);
        let mut events = new.events;
        tokio::spawn(pass_on(ends.spoken, new.feed, None));

        let mut view = SessionView::default();
        run_ended(&mut events, &mut view).await;
        assert_eq!(view.root.runs[0].cause, RunCause::Wake);

        drop(old.teardown);
        let mut old_view = SessionView::default();
        while let Some(told) = old_events.events.next().await {
            old_view.apply(&told);
        }
        assert!(old_view.root.runs.is_empty(), "{TAKEN_BY_THE_OLD}");
        drop(ends.teardown);
    }

    impl Rig {
        async fn send(&self, key: &str, command: Command) -> Result<CommandAck, ApiError> {
            let key = CommandKey(key.into());
            self.attached.session.post(key, command, None).await
        }
    }

    /// The session's rounds are billed in the folder from then on. Its
    /// permissions stay with the one it opened in, or a client could give the
    /// agent a folder by moving there. The end names what the runs spent.
    #[tokio::test]
    async fn a_tab_moves_its_session_but_not_its_grants() {
        let rig = rig(vec![Turn::Text(REPLY)]);
        let elsewhere = TempDir::new().unwrap();
        let info = rig.host.api().info();
        assert!(info.features.contains_key(feature::SET_CWD));
        let cwd = elsewhere.path().join(".");
        let moved = rig.send(ELSEWHERE, Command::SetCwd { cwd }).await;
        assert_eq!(moved, Ok(CommandAck::Accepted));
        let elsewhere = elsewhere.path().canonicalize().unwrap();
        let billed_in = elsewhere.to_string_lossy();
        assert_eq!(**rig.usage_cwd.load(), billed_in);
        let target = elsewhere.join(PLAN);
        let write = ToolKey::native(WRITE);
        let asked = rig
            .permissions
            .check(&write, &target.to_string_lossy(), None);
        assert!(
            matches!(asked, PermissionCheck::NeedsPrompt { .. }),
            "{NO_GRANT}: {asked:?}"
        );

        let input = PromptInput {
            text: REPLY.into(),
            images: Vec::new(),
        };
        rig.send(REPLY, Command::Prompt { input }).await.unwrap();
        let Rig {
            attached,
            spoken,
            teardown,
            state,
            id,
            ..
        } = rig;
        let Attached {
            mut events, feed, ..
        } = attached;
        tokio::spawn(pass_on(spoken, feed, Some(teardown)));
        let mut view = SessionView::default();
        let mut spent = None;
        while let Some(told) = events.events.next().await {
            if let SessionEvent::RunEnded { spent: run, .. } = &told.event {
                spent = Some(run.usage.clone());
            }
            view.apply(&told);
        }
        assert_eq!(view.cwd.as_deref(), Some(&*elsewhere));
        assert_eq!(Some(view.root.totals.usage), spent, "{UNBILLED}");
        let mut rows = usage_scan(&state.path().join(SESSIONS_DIR)).unwrap();
        let rows = rows.remove(&id).unwrap();
        let billed: Vec<&str> = rows.iter().map(|row| &*row.cwd).collect();
        assert_eq!(billed, [billed_in], "{ONCE}");
    }

    fn prompt(key: &str, run: InputId) -> LocalPost {
        let input = PromptInput {
            text: key.into(),
            images: Vec::new(),
        };
        let built = AgentInput {
            message: key.into(),
            mode: AgentMode::Build,
            images: Vec::new(),
            preamble: Vec::new(),
            earlier: Vec::new(),
            thinking: ThinkingConfig::default(),
            fast: false,
            workflow: false,
            prompt: None,
            source: InputSource::Tui,
        };
        LocalPost {
            key: CommandKey(key.into()),
            command: Command::Prompt { input },
            local: Some(LocalWork {
                run,
                input: LocalInput::Prompt {
                    input: built,
                    shown: false,
                },
            }),
        }
    }

    /// The host takes them in one step, so no save has only some of them. None is
    /// lost or runs twice.
    #[tokio::test]
    async fn prompts_posted_together_stay_together() {
        let mut rig = rig(Vec::new());
        let session = &mut rig.attached.session;
        let (requests, mut posted) = unbounded_channel();
        let host = mem::replace(&mut session.requests, requests);
        let acks = session.post_all(vec![prompt(FIRST, 1), prompt(SECOND, 1)]);
        assert!(host.send(posted.try_recv().expect(ONE_STEP)).is_ok());
        assert!(posted.try_recv().is_err(), "{ONE_STEP}");
        session.requests = host;
        let behind = rig.send(REPLY, Command::Compact { instructions: None });
        for (ack, key) in acks.into_iter().zip([FIRST, SECOND]) {
            let item = QueueItemId(key.into());
            assert_eq!(ack.await, Ok(CommandAck::Queued { item }));
        }
        behind.await.unwrap();

        let mut events = rig.attached.events.events;
        let mut heard: Vec<String> = Vec::new();
        while heard.len() < 3 {
            let told = events.next().await.expect(REPLY);
            let SessionEvent::Queue { items } = told.event else {
                continue;
            };
            for item in items.into_iter().map(|item| item.id.0) {
                if !heard.contains(&item) {
                    heard.push(item);
                }
            }
        }
        assert_eq!(heard, [FIRST, SECOND, REPLY]);
    }

    /// Two writers would not know of each other's saves, and one would bring back
    /// what the other deleted.
    #[tokio::test]
    async fn the_host_borrows_the_writer_of_its_frontend() {
        let rig = rig(Vec::new());
        let (told, mut warnings) = unbounded_channel();
        let storage = StateDir::from_path(rig.state.path().to_path_buf());
        let writer = Arc::new(StorageWriter::new(storage, told));
        rig.host.save_through(&writer);

        assert!(Arc::ptr_eq(&rig.host.host.writer(), &writer));
        let missing = SessionId(MakiId::generate().to_string());
        assert!(rig.host.api().delete(missing).await.is_err());
        assert!(Arc::into_inner(writer).is_some(), "{ONLY_BORROWED}");
        assert!(warnings.try_recv().is_err());
    }

    /// The frontend is this process and may plan in any file. Another client
    /// reaches the session too, and names only what the frontend did.
    #[tokio::test]
    async fn only_the_frontend_names_any_plan() {
        let rig = rig(Vec::new());
        let api = rig.host.api();
        let other = SubscribeRequest {
            session: rig.attached.session.info.id.clone(),
            subscriber: subscriber(),
            resume: None,
            rebind: None,
        };
        let other = api.subscribe(other).await.unwrap();
        let path = rig.state.path().join(PLAN);
        let set = Command::SetPlanFile {
            path: Some(path.clone()),
            shown: true,
        };
        let mode = Mode::Plan { path: Some(path) };
        let change = ConfigChange::Mode { mode };
        let commands = [(FIRST, set), (SECOND, Command::Config { change })];
        for (key, command) in &commands {
            let key = CommandKey((*key).into());
            let sent = api.send(&other.id, key, command.clone()).await;
            let is_refused = matches!(
                &sent,
                Err(ApiError::Rejected {
                    code: RejectCode::InvalidValue,
                    ..
                })
            );
            assert!(is_refused, "{command:?}: {sent:?}");
        }
        for (key, command) in commands {
            let own = rig.send(&format!("own-{key}"), command.clone()).await;
            assert_eq!(own, Ok(CommandAck::Accepted));
            let key = CommandKey(key.into());
            let sent = api.send(&other.id, key, command).await;
            assert_eq!(sent, Ok(CommandAck::Accepted));
        }
    }
}
