//! Sessions of a frontend in this process, the TUI. The host builds what they run
//! on from one stack, so the frontend changes models and settings with commands,
//! and never builds a provider or starts a process itself. The host writes their
//! files too, through the writer of the frontend, which holds the [`Recorder`] of
//! each session to read it and to take it back.

use std::mem;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use arc_swap::ArcSwap;
#[cfg(any(test, feature = "testing"))]
use maki_agent::Envelope;
use maki_agent::command::CustomCommand;
use maki_agent::headless::{AttachedParams, Connector};
use maki_agent::mcp;
use maki_agent::mcp::oauth::{self, Interaction};
use maki_agent::permissions::PermissionManager;
use maki_agent::session::StoredSession;
use maki_agent::tools::{LocalTools, QUESTION_TOOL_NAME, ToolRegistry};
use maki_agent::{
    AgentConfig, AgentMode, CallIds, CancelToken, History, HostPrompt, McpCommand, McpHandle,
    McpServerStatus, McpSnapshotReader, SessionDefaults, SessionMailbox, SharedMessages,
    ToolOutputLines,
};
use maki_config::ModelPolicy;
use maki_config::project::TrustState;
use maki_lua::EventHandle;
use maki_protocol::{Mode, SessionApi, SessionConfig, SessionId, Subscriber, Subscription};
use maki_providers::model::Model;
use maki_providers::models_cache::{ModelList, fetch_all_models_cached};
use maki_providers::provider::Provider;
use maki_providers::{ContextGauge, Timeouts};
use maki_storage::StateDir;
use maki_storage::id::{MakiId, SessionRef};
use maki_storage::sessions::{SessionClaim, StoredThinking};
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use super::driver::{Driver, Opening};
use super::earlier;
use super::lists::Lists;
use super::paths::{Plans, named_plan};
use super::place::Place;
use super::rows::Rows;
use super::shell::Shells;
use super::{
    HostParams, Hosted, LocalHost, LocalSession, Registration, agent_mode, chat_options,
    opened_history, usage_log, with_plan_file,
};
use crate::asks::question_tool;
#[cfg(any(test, feature = "testing"))]
use crate::lua::Observer;
use crate::lua::{LuaHost, LuaSession, PluginFeed};
use crate::persist::{Keep, Recorder, Recording, StorageWriter, WeakRecorder};
use crate::runtime::SessionRuntime;
use crate::services::commands::SessionCommands;
use crate::services::models::ModelCatalog;
use crate::services::quota::{self, Quotas};
use crate::services::trust;

const TWO_RECORDERS: &str = "a session has two open recorders";

/// What every session a frontend attaches runs on, built once from the
/// process's config.
pub struct AttachedStack {
    pub config: AgentConfig,
    pub tool_output_lines: ToolOutputLines,
    /// Each session a tab takes gets a fork, so its rules stay its own.
    pub permissions: Arc<PermissionManager>,
    /// How the user answered for the folder, which says where a project answer lands.
    pub trust: TrustState,
    /// One set of servers for every session, which the host stops.
    pub mcp: Option<McpHandle>,
    /// Which MCP config files could not be read, for people.
    pub mcp_error: Option<String>,
    pub timeouts: Timeouts,
    pub model_policy: Arc<ModelPolicy>,
    /// What the config asks for, which gives each model its thinking level until
    /// somebody picks one.
    pub defaults: SessionDefaults,
    /// Main agent only, so it stays off the seed, which subagents see.
    pub host_prompt: HostPrompt,
    /// The custom commands of the folder the process runs in, which each session expands.
    pub commands: Arc<[CustomCommand]>,
}

/// The frontend's ends of a session it attaches, and the session.
pub struct AttachRequest {
    /// The right to write the session, which names it. The host has it from here
    /// on, until [`Recorder::take`] gives it back.
    pub claim: SessionClaim,
    /// The session as it was loaded, or a new one, with the receipts the last process
    /// left unanswered.
    pub stored: Arc<StoredSession>,
    /// See [`Recording::is_on_disk`].
    pub is_on_disk: bool,
    /// What the session starts on, as the frontend shows it.
    pub model: Model,
    /// The settings the frontend starts the session with. `model` names
    /// [`Self::model`].
    pub config: SessionConfig,
    /// The session's own. The frontend shows and changes them too.
    pub permissions: Arc<PermissionManager>,
    /// What the session's models connect through, `None` for the providers
    /// the process registered.
    pub connector: Option<Arc<dyn Connector>>,
    pub mailbox: SessionMailbox,
    /// Where the frontend reads the transcript, published before
    /// [`AttachingHost::attach`] returns.
    pub mirror: SharedMessages,
    /// The plugin host, which hears of the session until [`PluginFeed::silence`] and
    /// answers for its prompt slots. The frontend answers what plugins read of it.
    pub plugins: EventHandle,
    pub stop: CancelToken,
    pub cwd: PathBuf,
    pub subscriber: Subscriber,
}

/// The frontend's hold on a session it attached. It is the session's first
/// subscriber, so `events` misses nothing.
pub struct Attached {
    pub session: LocalSession,
    pub events: Subscription,
    /// The session as the host stores it.
    pub saved: Recorder,
    /// How plugins hear of the session.
    pub plugins: PluginFeed,
}

/// A host its frontend attaches sessions to, with the stack they run on.
pub struct AttachingHost {
    host: Arc<LocalHost>,
    stack: AttachedStack,
    /// What the sessions tell and plugins read, as [`Self::fetch_models`] finds it.
    models: watch::Sender<ModelCatalog>,
    /// The recorder of each session attached here, by its id.
    recorders: Mutex<Vec<(MakiId, WeakRecorder)>>,
    /// See [`Self::overhear`].
    #[cfg(any(test, feature = "testing"))]
    observer: Mutex<Option<Observer>>,
    /// Signs in to the MCP servers that ask for it, once they are up.
    _mcp_logins: Option<AbortOnDrop>,
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl AttachingHost {
    /// Spawns the host's tasks, so it needs a runtime.
    pub fn new(mut params: HostParams, stack: AttachedStack) -> Self {
        let (models, known) = watch::channel(ModelCatalog::default());
        params.models = known;
        let mcp_logins = stack
            .mcp
            .clone()
            .map(|mcp| AbortOnDrop(tokio::spawn(authenticate_mcp(mcp))));
        let host = Arc::new(LocalHost::new(params));
        // So they hear of a removal also while no tab is open.
        host.registry.rules.enter(&stack.permissions);
        Self {
            host,
            stack,
            models,
            recorders: Mutex::default(),
            #[cfg(any(test, feature = "testing"))]
            observer: Mutex::default(),
            _mcp_logins: mcp_logins,
        }
    }

    /// Hosts a session its frontend runs in process, on the host's stack
    /// and the frontend's mirror and mailbox. The host connects
    /// its model, queues, batches, steers, dispatches and cancels its runs
    /// and routes its asks. Under an id already live here, the new session
    /// takes the id over, as a frontend reopening it ends the old one.
    ///
    /// The history names the messages stored before ids were kept as a
    /// reopen does, and tells the host every change, so the host's
    /// transcript is the agent's and a cursor into it holds.
    ///
    /// The host stores the session through the writer of
    /// [`Self::save_through`], and nothing without one.
    ///
    /// A result wakes the session once the frontend sent [`Command::HoldWakes`] with
    /// `false`, behind what it queues again.
    ///
    /// [`Command::HoldWakes`]: maki_protocol::Command::HoldWakes
    pub fn attach(&self, request: AttachRequest) -> Attached {
        let AttachRequest {
            claim,
            stored,
            is_on_disk,
            model,
            config,
            permissions,
            connector,
            mailbox,
            mirror,
            plugins,
            stop,
            cwd,
            subscriber,
        } = request;
        let id = claim.id();
        let session_ref = SessionRef::from(id);
        let usage_cwd = Arc::new(ArcSwap::from_pointee(stored.cwd.clone()));
        let host = &self.host;
        let stack = &self.stack;
        let session = SessionId(session_ref.to_string());
        let project_answers = trust::project_answers(&stack.trust);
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
        let is_thinking_picked = stored.meta.thinking_explicit;
        let history = History::new(opened_history(stored.messages().to_vec(), id))
            .with_call_ids(CallIds::stored(&stored))
            .with_frame(stored.frame().cloned())
            .with_mirror(Arc::clone(&mirror));
        let prefix = history.as_slice().to_vec();
        let usage = usage_log(&host.params.storage, id, Arc::clone(&usage_cwd));
        let (raise, raised) = unbounded_channel();
        let lua = LuaHost::shared(plugins.clone());
        let registry = Arc::clone(ToolRegistry::global_arc());
        let rows = Rows::new(Some(lua.clone()), registry, stack.tool_output_lines);
        // With the plugin off no session has the tool, whoever calls it.
        let has_question = ToolRegistry::global().has(QUESTION_TOOL_NAME);
        let question = has_question.then(|| {
            let tool = question_tool(raise, Some(lua));
            (QUESTION_TOOL_NAME.to_owned(), tool)
        });
        let local_tools: LocalTools = Arc::new(question.into_iter().collect());
        let shared = LuaHost::shared(plugins.clone());
        let ui = host.windows(shared.clone(), id);
        let lua = LuaSession::of_a_frontend(plugins, session_ref.clone());
        let prompt_slots = lua.prompt_slots();
        let plugins = PluginFeed::to(Some(lua));
        #[cfg(any(test, feature = "testing"))]
        if let Some(observer) = self.observer().clone() {
            plugins.observe(observer);
        }
        let params = AttachedParams {
            session_id: session_ref,
            model: model.clone(),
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
            gauge: ContextGauge::restored(stored.meta.context_size),
            host_prompt: stack.host_prompt.clone(),
            local_tools,
            prompt_slots,
            stop,
            usage: Some(usage),
        };
        let (runtime, events) = SessionRuntime::attach(params, plugins.clone());
        // Ahead of the first run, which reads the receipts this restores.
        let (saved, _) = Recorder::open(Recording {
            keep: Keep::Tab,
            is_lasting: false,
            claim,
            stored: Some(stored),
            is_on_disk,
            cwd: cwd.clone(),
            model,
            transcript: Arc::clone(runtime.transcript()),
            mailbox: runtime.mailbox().clone(),
            permissions: Arc::clone(runtime.permissions()),
            spend: runtime.spend().clone(),
            writer: host.writer_slot().clone(),
        });
        self.note_recorder(id, &saved);
        if host.registry.blanks().remove(&id) {
            saved.delete_emptied();
        }
        let queued_end = |call: &str| runtime.mailbox().queued_end(call);
        let earlier = saved.session().map_or_else(Vec::new, |opened| {
            earlier::told_whole(&opened, &prefix, queued_end)
        });
        let steering = runtime.steering();
        let start_plan = named_plan(&mode).map(Path::to_path_buf);
        let plans = Plans::new(host.params.storage.clone(), start_plan);
        let opening = Opening {
            session: session.clone(),
            cwd: cwd.clone(),
            place: Place::at(&cwd),
            model: config.model,
            mode,
            defaults,
            configured: stack.defaults,
            notices: Vec::new(),
            is_thinking_picked,
            commands: SessionCommands::new(Arc::clone(&stack.commands), self.mcp_reader()),
            mcp: stack.mcp.clone(),
            lists: Lists::new(
                host.params.models.clone(),
                stack.mcp.clone(),
                stack.mcp_error.clone(),
            ),
            shells: Shells::new(stack.config.clone(), host.params.settings.retained_bytes),
            quotas: Quotas::new(stack.timeouts),
            storage: host.params.storage.clone(),
            usage_cwd: Some(usage_cwd),
            history: prefix,
            earlier,
            rows,
            context_window,
            context_cap: config.context_window,
            carried: None,
            project_answers,
            settings: host.params.settings.clone(),
            lua: Some(shared),
            ui,
            wakes: true,
            recorder: saved.clone(),
            writer: None,
        };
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
        let subscription = driver.subscribe_frontend(subscriber.clone());
        let inboxes = driver.inboxes();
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
                inboxes,
            },
            events: subscription,
            saved,
            plugins,
        }
    }

    fn recorders(&self) -> MutexGuard<'_, Vec<(MakiId, WeakRecorder)>> {
        self.recorders
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Two open recorders would each write over what the other stored.
    fn note_recorder(&self, id: MakiId, saved: &Recorder) {
        let mut recorders = self.recorders();
        recorders.retain(|(_, recorder)| recorder.upgrade().is_some());
        let is_open =
            |(other, recorder): &(MakiId, WeakRecorder)| *other == id && recorder.is_open();
        let has_another = recorders.iter().any(is_open);
        debug_assert!(!has_another, "{TWO_RECORDERS}: {id}");
        recorders.push((id, saved.downgrade()));
    }

    /// The frontend goes, and what still runs here has no say in the files any more.
    /// Each session it did not take back is written once more and let go of, so the
    /// next host can open it whatever hangs in this one.
    pub fn seal_sessions(&self) {
        for (_, recorder) in mem::take(&mut *self.recorders()) {
            drop(recorder.upgrade().and_then(|recorder| recorder.take()));
        }
    }

    /// From here on the host writes and deletes through the frontend's writer, so
    /// both use the one slot a session has there, and what fails is told in the
    /// frontend and not on stderr. The host only borrows it, so the frontend can
    /// still shut it down.
    pub fn save_through(&self, writer: &Arc<StorageWriter>) {
        self.host.save_through(writer);
    }

    /// Where another client reaches the sessions attached here.
    #[cfg(any(test, feature = "testing"))]
    pub fn api(&self) -> &LocalHost {
        &self.host
    }

    /// What of the host is of no session, as any client asks for it.
    pub fn shared_api(&self) -> Arc<dyn SessionApi> {
        Arc::clone(&self.host) as _
    }

    /// `observer` hears all that each session attached from here on says, ahead of its
    /// host, and what comes too late for that.
    #[cfg(any(test, feature = "testing"))]
    pub fn overhear(&self, observer: impl Fn(&Envelope) + Send + Sync + 'static) {
        *self.observer() = Some(Arc::new(observer));
    }

    #[cfg(any(test, feature = "testing"))]
    fn observer(&self) -> MutexGuard<'_, Option<Observer>> {
        self.observer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A new tab's own permissions, as the process started them.
    pub fn permissions(&self) -> Arc<PermissionManager> {
        Arc::new(self.stack.permissions.fork())
    }

    pub fn model_policy(&self) -> &Arc<ModelPolicy> {
        &self.stack.model_policy
    }

    /// What the process runs every session here with.
    pub fn config(&self) -> &AgentConfig {
        &self.stack.config
    }

    /// The catalog a model picker lists, under the host's model policy: the
    /// cached one first, then each time a provider answers, with a warning
    /// for one that could not list its models.
    pub async fn fetch_models(&self, mut on_update: impl FnMut(ModelList, Option<String>)) {
        let tell = |list: ModelList, warning| {
            self.models
                .send_replace(ModelCatalog::new(list.specs.clone()));
            on_update(list, warning);
        };
        fetch_all_models_cached(&self.stack.model_policy, tell).await;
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

    /// The provider a live session runs `slug` on, else a fresh one.
    pub async fn provider(&self, slug: &str) -> Result<Arc<dyn Provider>, String> {
        quota::provider(&self.host.registry.live(), slug, self.stack.timeouts).await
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use std::{fs, iter, mem, slice};

    use futures::{FutureExt, StreamExt};
    use maki_agent::command::CommandScope;
    use maki_agent::permissions::PermissionCheck;
    use maki_agent::tools::test_support::mock_tool;
    use maki_agent::tools::{ToolAudience, ToolSource};
    use maki_agent::{AgentSeed, CancelTrigger, HistorySnapshot, PermissionsConfig};
    use maki_config::project::{self, TrustMode};
    use maki_config::{ModelDefaults, ToolKey, install_model_settings};
    use maki_lua::test_support::{RequestProbe, probed_event_handle};
    use maki_lua::{Interaction, PluginHost};
    use maki_protocol::{
        ApiError, AskAnswer, AskKinds, ClientInfo, ClientKind, Command, CommandAck, CommandKey,
        ConfigChange, McpStatus, PlanFile, PlanOffer, PromptInput, QueueItemId, QueuedWork,
        RejectCode, RunCause, SessionApi, SessionEvent, SessionView, SubscribeRequest, ToolCallId,
    };
    use maki_providers::provider::BoxFuture;
    use maki_providers::{AgentError, ContentBlock, Message, Role};
    use maki_storage::paths::tilde;
    use maki_storage::sessions::{Effort, SESSIONS_DIR};
    use maki_storage::usage::{flush, usage_scan};
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::Notify;
    use tokio::time::sleep;

    use super::*;
    use crate::persist::{Draft, Leaving, Taken};
    use crate::testing::{ScriptedProvider, Turn};

    const FIRST: &str = "k-1";
    const SECOND: &str = "k-2";
    const THIRD: &str = "k-3";
    const REPLY: &str = "done";
    const GREET: &str = "greet";
    const GREETING: &str = "Greet $ARGUMENTS";
    const CLIENT: &str = "attached-tests";
    const PLAN: &str = "plan.md";
    const WRITE: &str = "write";
    const ELSEWHERE: &str = "elsewhere";
    const NO_GRANT: &str = "a folder the session moved to must still ask for a write";
    const ONE_STEP: &str = "prompts posted together must reach the host as one request";
    const TOOK_UNHEARD: &str = "a run took a prompt its host had not heard of";
    /// Of [`ScriptedProvider::model`].
    const FIRST_MODEL: &str = "scripted/scripted-model";
    const OTHER_MODEL: &str = "anthropic/claude-opus-4-6";
    const DIED: &str = "the agent is gone";
    const LOST_WITH_IT: &str = "a prompt nobody read stays queued as the agent dies";
    const ONLY_BORROWED: &str = "a frontend must still be able to shut its writer down";
    /// The paused clock moves on only once nothing else can.
    const A_WHILE: Duration = Duration::from_secs(1);
    const ONCE: &str = "a round is billed once, where the session was by then";
    const TAKEN_BY_THE_OLD: &str = "a host that lets go of its session starts no more runs";
    const GIVEN_TWICE: &str = "a host that was left gave out a wake the next one has";
    const AHEAD_OF_THE_QUEUE: &str = "a result ran ahead of what the tab had waiting";
    const UNTOLD: &str = "nobody says that a result waits";
    const HELD_ON: &str = "nobody but the frontend holds on to a session that is over";
    const WROTE_LATE: &str = "a session taken back is nobody else's to write";
    const PICKED: StoredThinking = StoredThinking::Effort {
        level: Effort::High,
    };
    const NAMED: StoredThinking = StoredThinking::Effort { level: Effort::Low };
    const DEFAULT: StoredThinking = StoredThinking::Effort {
        level: Effort::Medium,
    };
    const CALL: &str = "toolu_question";
    /// More than the host names for a client on a wire.
    const STORED_CALLS: usize = 300;
    const HEADED: &str = "headed";
    const MOVED: &str = "toolu_moved";
    const NEVER_NAMED: &str = "the plugin never named the call";
    /// Only its own thread knows what a call of it is about.
    const HEADED_SOURCE: &str = r#"
maki.api.register_tool({
  name = "headed",
  description = "names its calls",
  schema = { type = "object", properties = { of = { type = "string" } } },
  audiences = { "main" },
  header = function(input)
    return "about " .. input.of
  end,
  handler = function()
    return "unused"
  end,
})
"#;
    const CONFIG_DIR: &str = ".maki";
    const CONFIG_FILE: &str = "mcp.toml";
    const OFF: &str = "off";
    const SERVERS: &str = r#"
[mcp.off]
command = ["/nonexistent/mcp-server"]
enabled = false
"#;
    const BAD_CONFIG: &str = "failed to parse mcp.toml";
    const UNBILLED: &str = "the end must name what the runs spent";

    struct Rig {
        host: AttachingHost,
        attached: Attached,
        permissions: Arc<PermissionManager>,
        teardown: CancelTrigger,
        id: MakiId,
        writer: Arc<StorageWriter>,
        storage: StateDir,
        state: TempDir,
    }

    fn subscriber() -> Subscriber {
        Subscriber {
            asks: AskKinds::default(),
            client: ClientInfo {
                name: CLIENT.into(),
                version: CLIENT.into(),
                kind: ClientKind::Tui,
            },
        }
    }

    /// Also returns what ends the session.
    fn request(
        claim: SessionClaim,
        stored: Arc<StoredSession>,
        script: Vec<Turn>,
        permissions: &Arc<PermissionManager>,
    ) -> (AttachRequest, CancelTrigger) {
        let (teardown, stop) = CancelToken::new();
        let model = ScriptedProvider::model();
        let request = AttachRequest {
            mailbox: SessionMailbox::register(claim.id()),
            claim,
            cwd: PathBuf::from(&stored.cwd),
            stored,
            is_on_disk: false,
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
            mirror: Arc::new(ArcSwap::from_pointee(HistorySnapshot::default())),
            plugins: EventHandle::disconnected_for_test(),
            stop,
            subscriber: subscriber(),
        };
        (request, teardown)
    }

    fn rig(script: Vec<Turn>) -> Rig {
        rig_heard_by(EventHandle::disconnected_for_test(), script)
    }

    fn rig_heard_by(plugins: EventHandle, script: Vec<Turn>) -> Rig {
        rig_on(None, plugins, script)
    }

    fn rig_on(mcp: Option<McpHandle>, plugins: EventHandle, script: Vec<Turn>) -> Rig {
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
            trust: TrustState::Inert,
            mcp,
            mcp_error: Some(BAD_CONFIG.into()),
            timeouts: Timeouts::default(),
            model_policy: Arc::default(),
            defaults: SessionDefaults::default(),
            host_prompt: HostPrompt::default(),
            commands: Arc::from([greet()]),
        };
        let storage = StateDir::from_path(cwd.clone());
        let host = AttachingHost::new(HostParams::attached(storage.clone()), stack);
        let writer = Arc::new(StorageWriter::new(storage.clone(), unbounded_channel().0));
        host.save_through(&writer);
        let claim = SessionClaim::fresh(&storage);
        let id = claim.id();
        let model = ScriptedProvider::model().spec();
        let mut session = StoredSession::new(&model, &cwd.to_string_lossy());
        session.id = id;
        let (request, teardown) = request(claim, Arc::new(session), script, &permissions);
        let request = AttachRequest { plugins, ..request };
        let attached = host.attach(request);
        Rig {
            host,
            attached,
            permissions,
            teardown,
            id,
            writer,
            storage,
            state,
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

    /// What a tab says once its restored queue is in.
    async fn let_wake(session: &LocalSession) {
        let command = Command::HoldWakes { on: false };
        let sent = session.post(CommandKey(SECOND.into()), command);
        sent.await.unwrap();
    }

    /// Runs named by their inputs end like any other, so the session is idle
    /// after one that no client sent.
    #[tokio::test(start_paused = true)]
    async fn a_woken_run_leaves_a_tab_idle() {
        let rig = rig(vec![Turn::Text(REPLY), Turn::Text(REPLY)]);
        let Attached {
            session,
            mut events,
            ..
        } = rig.attached;
        let mut view = SessionView::default();
        let_wake(&session).await;

        notify(rig.id);
        run_ended(&mut events, &mut view).await;
        let input = PromptInput {
            text: REPLY.into(),
            images: Vec::new(),
        };
        let command = Command::Prompt { input };
        let sent = session.post(CommandKey(FIRST.into()), command);
        sent.await.unwrap();
        run_ended(&mut events, &mut view).await;

        let causes: Vec<&RunCause> = view.root.runs.iter().map(|run| &run.cause).collect();
        let items = vec![QueueItemId(FIRST.into())];
        assert_eq!(causes, [&RunCause::Wake, &RunCause::Prompt { items }]);
        drop(rig.teardown);
    }

    /// Without waiting for the driver, or the first frame would lack them.
    #[tokio::test]
    async fn a_tab_gets_every_call_of_its_session_at_once() {
        let rig = rig(Vec::new());
        let claim = SessionClaim::fresh(&rig.storage);
        let mut stored = StoredSession::new(&ScriptedProvider::model().spec(), ELSEWHERE);
        stored.id = claim.id();
        for nth in 0..STORED_CALLS {
            let id = nth.to_string();
            stored.push_message(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::tool_use(id.as_str(), WRITE, json!({}))],
                ..Message::default()
            });
            stored.push_message(Message {
                content: vec![ContentBlock::tool_result(id, REPLY, false)],
                ..Message::default()
            });
        }
        let (request, _teardown) = request(claim, Arc::new(stored), Vec::new(), &rig.permissions);
        let mut events = rig.host.attach(request).events;

        let mut view = SessionView::default();
        while let Some(Some(told)) = events.events.next().now_or_never() {
            view.apply(&told);
        }

        assert_eq!(view.root.calls.len(), STORED_CALLS);
        let mut calls = view.root.calls.values();
        assert!(calls.all(|state| state.call.output.is_some()));
    }

    /// `/tasks` lists them before anybody saw their rows. Any other call is named once its
    /// row is seen.
    #[tokio::test]
    async fn a_tab_hears_what_the_calls_that_moved_are_about() {
        let registry = Arc::clone(ToolRegistry::global_arc());
        let plugins = PluginHost::start(registry, Interaction::None, true).unwrap();
        plugins.load_source(HEADED, HEADED_SOURCE).unwrap();
        let rig = rig(Vec::new());
        let claim = SessionClaim::fresh(&rig.storage);
        let mut stored = StoredSession::new(&ScriptedProvider::model().spec(), ELSEWHERE);
        stored.id = claim.id();
        let ids = [CALL, MOVED];
        let made = ids.map(|id| ContentBlock::tool_use(id, HEADED, json!({ "of": id })));
        stored.push_message(Message {
            role: Role::Assistant,
            content: made.to_vec(),
            ..Message::default()
        });
        stored.push_message(Message {
            content: ids
                .map(|id| ContentBlock::tool_result(id, REPLY, false))
                .to_vec(),
            receipts: vec![MOVED.into()],
            ..Message::default()
        });
        let (request, _teardown) = request(claim, Arc::new(stored), Vec::new(), &rig.permissions);
        let mut events = rig.host.attach(request).events.events;

        let mut view = SessionView::default();
        let name_of = |view: &SessionView, id: &str| {
            let state = view.root.calls.get(&ToolCallId(id.into()))?;
            state.call.summary.clone()
        };
        let about = format!("about {MOVED}");
        while name_of(&view, MOVED).as_ref() != Some(&about) {
            view.apply(&events.next().await.expect(NEVER_NAMED));
        }
        assert_eq!(name_of(&view, CALL).as_deref(), Some(HEADED));
    }

    fn is_off(view: &SessionView) -> bool {
        let mut servers = view.mcp.iter();
        servers.any(|server| server.name == OFF && server.status == McpStatus::Disabled)
    }

    /// The tabs run on one set of servers. A config file that nobody can read has no server
    /// to show the error at, so each tab hears of it too.
    #[tokio::test]
    async fn a_server_switched_in_one_tab_shows_in_the_other() {
        let cwd = TempDir::new().unwrap();
        let dir = cwd.path().join(CONFIG_DIR);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(CONFIG_FILE), SERVERS).unwrap();
        let trusted = project::resolve_noninteractive(cwd.path(), TrustMode::Session);
        let (servers, _) = mcp::start(cwd.path(), trusted.project_config).await;
        let rig = rig_on(servers, EventHandle::disconnected_for_test(), Vec::new());
        let claim = SessionClaim::fresh(&rig.storage);
        let mut stored = StoredSession::new(&ScriptedProvider::model().spec(), ELSEWHERE);
        stored.id = claim.id();
        let (request, _teardown) = request(claim, Arc::new(stored), Vec::new(), &rig.permissions);
        let mut other = rig.host.attach(request).events;
        let mut view = SessionView::default();
        while !is_off(&view) {
            view.apply(&other.events.next().await.unwrap());
        }
        assert_eq!(view.mcp_error.as_deref(), Some(BAD_CONFIG));

        let server = OFF.into();
        let enabled = true;
        let toggle = Command::McpToggle { server, enabled };
        rig.send(FIRST, toggle).await.unwrap();

        while is_off(&view) {
            view.apply(&other.events.next().await.unwrap());
        }
    }

    /// Both hosts wait on one mailbox until the old one is gone. The old one goes to
    /// sleep all the same, or the paused clock would never move on.
    #[tokio::test(start_paused = true)]
    async fn a_reload_leaves_the_wake_to_the_new_host() {
        let old = rig(Vec::new());
        let_wake(&old.attached.session).await;
        let mut old_events = old.attached.events;
        old.attached.session.withdraw();
        notify(old.id);
        sleep(A_WHILE).await;
        let script = vec![Turn::Text(REPLY)];
        let Taken { session, claim, .. } = old.attached.saved.take().unwrap();
        let (request, teardown) = request(claim, session, script, &old.permissions);
        let new = old.host.attach(request);
        let_wake(&new.session).await;
        let mut events = new.events;

        let mut view = SessionView::default();
        run_ended(&mut events, &mut view).await;
        assert_eq!(view.root.runs[0].cause, RunCause::Wake);

        drop(old.teardown);
        let mut old_view = SessionView::default();
        while let Some(told) = old_events.events.next().await {
            old_view.apply(&told);
        }
        assert!(old_view.root.runs.is_empty(), "{TAKEN_BY_THE_OLD}");
        drop(teardown);
    }

    /// A tab sends what waited in the file again, which takes its time. The result goes
    /// along with that and starts no run of its own.
    #[tokio::test(start_paused = true)]
    async fn a_result_waits_for_the_restored_queue() {
        let rig = rig(vec![Turn::Text(REPLY)]);
        notify(rig.id);
        sleep(A_WHILE).await;
        drop(rig.attached.session.post_all(vec![prompt(FIRST)]));
        let_wake(&rig.attached.session).await;

        let mut events = rig.attached.events;
        let mut view = SessionView::default();
        run_ended(&mut events, &mut view).await;
        sleep(A_WHILE).await;
        while let Some(Some(told)) = events.events.next().now_or_never() {
            view.apply(&told);
        }

        let causes: Vec<&RunCause> = view.root.runs.iter().map(|run| &run.cause).collect();
        let items = vec![QueueItemId(FIRST.into())];
        assert_eq!(
            causes,
            [&RunCause::Prompt { items }],
            "{AHEAD_OF_THE_QUEUE}"
        );
        assert!(!view.wakes);
        drop(rig.teardown);
    }

    /// The first catch-up says so, or the tab would read as idle until the next event.
    #[tokio::test(start_paused = true)]
    async fn a_tab_opens_knowing_of_the_result_that_waits() {
        let rig = rig(Vec::new());
        rig.attached.session.withdraw();
        notify(rig.id);
        let Taken { session, claim, .. } = rig.attached.saved.take().unwrap();
        let (request, _teardown) = request(claim, session, Vec::new(), &rig.permissions);

        let mut next = rig.host.attach(request);
        let mut view = SessionView::default();
        loop {
            let told = next.events.events.next().await.unwrap();
            if matches!(told.event, SessionEvent::ReplayComplete) {
                break;
            }
            view.apply(&told);
        }

        assert!(view.wakes, "{UNTOLD}");
    }

    /// A session that connects through it takes no input until then, so it reads no result.
    struct Hangs(Arc<Notify>);

    impl Connector for Hangs {
        fn connect<'a>(
            &'a self,
            _: &'a mut Model,
            _: Timeouts,
        ) -> BoxFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
            Box::pin(async move {
                self.0.notified().await;
                Err(AgentError::Channel)
            })
        }
    }

    /// The frontend gives the wake back as it leaves. The old host hears of its end only
    /// once the new one claimed that wake, and must not have it run again.
    #[tokio::test(start_paused = true)]
    async fn a_host_that_was_left_gives_no_wake_back() {
        let rig = rig(Vec::new());
        let Taken { session, claim, .. } = rig.attached.saved.take().unwrap();
        let (request, teardown) = request(claim, session, Vec::new(), &rig.permissions);
        let mailbox = request.mailbox.clone();
        let connects = Arc::new(Notify::new());
        let request = AttachRequest {
            connector: Some(Arc::new(Hangs(Arc::clone(&connects)))),
            ..request
        };
        let left = rig.host.attach(request);
        let_wake(&left.session).await;
        notify(rig.id);
        sleep(A_WHILE).await;
        assert!(mailbox.has_notices());
        assert!(!mailbox.backlog().wake, "the run claimed it");

        left.session.withdraw();
        mailbox.give_back_wake();
        assert!(mailbox.claim_wake());
        drop(teardown);
        connects.notify_one();
        let mut events = left.events.events;
        while events.next().await.is_some() {}

        assert!(!mailbox.backlog().wake, "{GIVEN_TWICE}");
    }

    impl Rig {
        async fn send(&self, key: &str, command: Command) -> Result<CommandAck, ApiError> {
            let key = CommandKey(key.into());
            self.attached.session.post(key, command).await
        }
    }

    /// The session's rounds are billed in the folder from then on. Its
    /// permissions stay with the one it opened in, or a client could give the
    /// agent a folder by moving there. The end names what the runs spent.
    #[tokio::test]
    async fn a_tab_moves_its_session_but_not_its_grants() {
        let rig = rig(vec![Turn::Text(REPLY)]);
        let elsewhere = TempDir::new().unwrap();
        let cwd = elsewhere.path().join(".");
        let moved = rig.send(ELSEWHERE, Command::SetCwd { cwd }).await;
        assert_eq!(moved, Ok(CommandAck::Accepted));
        let elsewhere = elsewhere.path().canonicalize().unwrap();
        let billed_in = elsewhere.to_string_lossy();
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
            teardown,
            state,
            id,
            ..
        } = rig;
        let mut events = attached.events;
        let mut teardown = Some(teardown);
        let mut view = SessionView::default();
        let mut spent = None;
        while let Some(told) = events.events.next().await {
            if let SessionEvent::RunEnded { spent: run, .. } = &told.event {
                spent = Some(run.usage.clone());
                drop(teardown.take());
            }
            view.apply(&told);
        }
        assert_eq!(view.cwd.as_deref(), Some(&*elsewhere));
        let shown = view.location.map(|location| location.folder);
        assert_eq!(shown, Some(tilde(&elsewhere)));
        assert_eq!(Some(view.root.totals.usage), spent, "{UNBILLED}");
        flush().await;
        let mut rows = usage_scan(&state.path().join(SESSIONS_DIR)).unwrap();
        let rows = rows.remove(&id).unwrap();
        let billed: Vec<&str> = rows.iter().map(|row| &*row.cwd).collect();
        assert_eq!(billed, [billed_in], "{ONCE}");
    }

    /// A tool of his own under the name answers by itself, and raises nothing.
    #[test_case(QUESTION_TOOL_NAME, 1 ; "bundled")]
    #[test_case(CLIENT, 0 ; "of_the_user")]
    #[tokio::test]
    async fn the_host_asks_the_question_of_a_tab(plugin: &str, asked: usize) {
        let source = ToolSource {
            plugin: plugin.into(),
        };
        let tool = mock_tool(QUESTION_TOOL_NAME, ToolAudience::MAIN);
        ToolRegistry::global().register(tool, source).unwrap();
        let input = json!({ "questions": [{ "question": ELSEWHERE }] });
        let call = Turn::tool(CALL, QUESTION_TOOL_NAME, input);
        let mut rig = rig(vec![call, Turn::Text(REPLY)]);
        let input = PromptInput {
            text: REPLY.into(),
            images: Vec::new(),
        };
        rig.send(FIRST, Command::Prompt { input }).await.unwrap();

        let mut asks = 0;
        loop {
            let told = rig.attached.events.events.next().await.unwrap();
            match told.event {
                SessionEvent::Ask { id: ask, .. } => {
                    asks += 1;
                    let answer = AskAnswer::Dismissed;
                    let command = Command::Answer { ask, answer };
                    rig.send(SECOND, command).await.unwrap();
                }
                SessionEvent::RunEnded { .. } => break,
                _ => {}
            }
        }
        assert_eq!(asks, asked);
        drop(rig.teardown);
    }

    fn prompt(key: &str) -> (CommandKey, Command) {
        let input = PromptInput {
            text: key.into(),
            images: Vec::new(),
        };
        (CommandKey(key.into()), Command::Prompt { input })
    }

    fn greet() -> CustomCommand {
        CustomCommand {
            name: GREET.into(),
            description: String::new(),
            content: GREETING.into(),
            scope: CommandScope::User,
            accepts_args: true,
            argument_hint: None,
        }
    }

    /// The queue has what the user typed and the model reads what that stands for, as in a
    /// session of any other client.
    #[tokio::test]
    async fn a_session_of_a_frontend_expands_its_commands() {
        let mut rig = rig(vec![Turn::Text(REPLY)]);
        let line = format!("/user:{GREET} {CLIENT}");
        let input = PromptInput {
            text: line.clone(),
            images: Vec::new(),
        };
        rig.send(FIRST, Command::Prompt { input }).await.unwrap();

        let mut view = SessionView::default();
        let mut queued = Vec::new();
        while view.root.runs.last().is_none_or(|run| run.ended.is_none()) {
            let told = rig.attached.events.events.next().await.unwrap();
            view.apply(&told);
            if let SessionEvent::Queue { items } = told.event {
                queued.extend(items.into_iter().map(|item| item.work));
            }
        }

        let [QueuedWork::Prompt { input, command, .. }] = &queued[..] else {
            panic!("{queued:?}");
        };
        assert_eq!(input.text, line);
        assert!(command.is_some());
        let asked = view.root.transcript[0].message.user_text();
        assert_eq!(asked, Some(format!("Greet {CLIENT}").as_str()));
        drop(rig.teardown);
    }

    /// A tab says each change ahead of the prompt it is for. The last two wait behind the
    /// first, and neither may join a run of the other workflow.
    #[tokio::test]
    async fn a_prompt_runs_in_the_workflow_it_was_sent_under() {
        let mut rig = rig(vec![
            Turn::Text(REPLY),
            Turn::Text(REPLY),
            Turn::Text(REPLY),
        ]);
        let workflow = |key: &str, on| {
            let change = ConfigChange::Workflow { on };
            (CommandKey(key.into()), Command::Config { change })
        };
        let posts = vec![
            prompt(FIRST),
            workflow(GREET, true),
            prompt(SECOND),
            workflow(REPLY, false),
            prompt(THIRD),
        ];
        drop(rig.attached.session.post_all(posts));

        let mut view = SessionView::default();
        let mut sent = Vec::new();
        let ended = |view: &SessionView| {
            let runs = view.root.runs.iter();
            runs.filter(|run| run.ended.is_some()).count()
        };
        while ended(&view) < 3 {
            let told = rig.attached.events.events.next().await.unwrap();
            view.apply(&told);
            if let SessionEvent::Queue { items } = &told.event
                && let Some(item) = items.last()
                && let QueuedWork::Prompt { workflow, .. } = &item.work
            {
                sent.push(*workflow);
            }
        }

        assert_eq!(sent, [false, true, false]);
        let shared = view.root.runs.iter().map(|run| run.cause.items().len());
        assert_eq!(shared.collect::<Vec<_>>(), [1, 1, 1]);
        drop(rig.teardown);
    }

    /// The host takes them in one step, so no save has only some of them. None is
    /// lost or runs twice.
    #[tokio::test]
    async fn prompts_posted_together_stay_together() {
        let mut rig = rig(vec![Turn::Stall(REPLY)]);
        let session = &mut rig.attached.session;
        let (requests, mut posted) = unbounded_channel();
        let host = mem::replace(&mut session.requests, requests);
        let acks = session.post_all(vec![prompt(FIRST), prompt(SECOND)]);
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

    /// The agent has the first one by then, so a steer waits behind it.
    #[tokio::test]
    async fn a_steer_queues_behind_the_prompt_that_runs() {
        let rig = rig(Vec::new());
        let input = PromptInput {
            text: SECOND.into(),
            images: Vec::new(),
        };
        let steer = (CommandKey(SECOND.into()), Command::Steer { input });
        drop(rig.attached.session.post_all(vec![prompt(FIRST), steer]));

        let mut events = rig.attached.events.events;
        let queue = loop {
            if let SessionEvent::Queue { items } = events.next().await.unwrap().event
                && items.len() > 1
            {
                break items;
            }
        };
        let queue: Vec<String> = queue.into_iter().map(|item| item.id.0).collect();
        assert_eq!(queue, [FIRST, SECOND]);
    }

    /// The second prompt comes with a new offer while the queue still lists the first.
    #[tokio::test]
    async fn a_run_is_not_offered_the_prompt_it_has() {
        let mut rig = rig(vec![Turn::Text(REPLY), Turn::Text(REPLY)]);
        let prompts = vec![prompt(FIRST), prompt(SECOND)];
        drop(rig.attached.session.post_all(prompts));
        let mut view = SessionView::default();
        run_ended(&mut rig.attached.events, &mut view).await;

        let items = [FIRST, SECOND].map(|key| QueueItemId(key.into()));
        assert_eq!(view.root.runs[0].cause.items(), items);
        assert_eq!(view.root.transcript.len(), 4);
    }

    /// Takes the agent down as it connects for the last time. The host hands over what it
    /// can meanwhile.
    struct Dies {
        model: ScriptedProvider,
        connects_left: AtomicUsize,
    }

    impl Connector for Dies {
        fn connect<'a>(
            &'a self,
            model: &'a mut Model,
            timeouts: Timeouts,
        ) -> BoxFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
            Box::pin(async move {
                sleep(A_WHILE).await;
                let left = self.connects_left.fetch_sub(1, Ordering::Relaxed);
                assert!(left > 0, "{DIED}");
                self.model.connect(model, timeouts).await
            })
        }
    }

    /// The run of a prompt has no message yet, or never started. Nothing tells the recorder
    /// that it ended.
    #[test_case(0 ; "ahead_of_the_run")]
    #[test_case(1 ; "as_the_run_starts")]
    #[tokio::test(start_paused = true)]
    async fn a_prompt_of_an_agent_that_panics_stays_queued(connects_left: usize) {
        let rig = rig(Vec::new());
        let Taken { session, claim, .. } = rig.attached.saved.take().unwrap();
        let (request, _teardown) = request(claim, session, Vec::new(), &rig.permissions);
        let request = AttachRequest {
            connector: Some(Arc::new(Dies {
                model: ScriptedProvider::new(Vec::new()),
                connects_left: connects_left.into(),
            })),
            ..request
        };
        let Attached {
            session,
            saved,
            mut events,
            ..
        } = rig.host.attach(request);
        // A run connects the model it finds changed.
        let change = ConfigChange::Model {
            model: OTHER_MODEL.into(),
        };
        let switched = session.post(CommandKey(SECOND.into()), Command::Config { change });
        switched.await.unwrap();
        drop(session.post_all(vec![prompt(FIRST)]));

        let mut started = 0;
        while let Some(told) = events.events.next().await {
            started += usize::from(matches!(told.event, SessionEvent::RunStarted { .. }));
        }

        assert_eq!(started, 1);
        let queued = saved.take().unwrap().session.meta.queued_messages.clone();
        assert_eq!(queued, [FIRST], "{LOST_WITH_IT}");
    }

    /// Two writers would not know of each other's saves, and one would bring back
    /// what the other deleted.
    #[tokio::test]
    async fn the_host_borrows_the_writer_of_its_frontend() {
        let rig = rig(Vec::new());
        let (told, mut warnings) = unbounded_channel();
        let writer = Arc::new(StorageWriter::new(rig.storage.clone(), told));
        rig.host.save_through(&writer);

        assert!(Arc::ptr_eq(&rig.host.host.writer(), &writer));
        let missing = SessionId(MakiId::generate().to_string());
        assert!(rig.host.api().delete(missing).await.is_err());
        assert!(Arc::into_inner(writer).is_some(), "{ONLY_BORROWED}");
        assert!(warnings.try_recv().is_err());
    }

    impl Rig {
        fn file(&self) -> String {
            let path = self.state.path().join(SESSIONS_DIR);
            fs::read_to_string(path.join(format!("{}.jsonl", self.id))).unwrap()
        }

        /// A prompt, until its run ended or else until the model began to answer.
        async fn work(&mut self, script_ends: bool) {
            let input = PromptInput {
                text: FIRST.into(),
                images: Vec::new(),
            };
            self.send(FIRST, Command::Prompt { input }).await.unwrap();
            let mut view = SessionView::default();
            if script_ends {
                run_ended(&mut self.attached.events, &mut view).await;
                return;
            }
            while view.root.streaming.is_empty() {
                view.apply(&self.attached.events.events.next().await.unwrap());
            }
        }

        /// The frontend goes, and the session with it.
        async fn end(&mut self) {
            drop(mem::replace(&mut self.teardown, CancelToken::new().0));
            while self.attached.events.events.next().await.is_some() {}
        }
    }

    impl Rig {
        /// What plugins hear of a prompt, each checked to be of the session.
        async fn heard(&mut self, probe: &RequestProbe, key: &str) -> Vec<String> {
            let input = PromptInput {
                text: key.into(),
                images: Vec::new(),
            };
            self.send(key, Command::Prompt { input }).await.unwrap();
            self.run_heard(probe, &mut SessionView::default()).await
        }

        /// The same until a run ends, which `view` folds.
        async fn run_heard(&mut self, probe: &RequestProbe, view: &mut SessionView) -> Vec<String> {
            let id = self.id.to_string();
            let mut heard = Vec::new();
            let mut is_over = false;
            while !is_over {
                // Also answers the run, which asks plugins for its prompt slots.
                is_over = tokio::select! {
                    biased;
                    () = run_ended(&mut self.attached.events, view) => true,
                    () = sleep(A_WHILE) => false,
                };
                for (event, data) in iter::from_fn(|| probe.try_recv_autocmd()) {
                    assert_eq!(data["session_id"], id);
                    heard.push(event);
                }
            }
            heard
        }
    }

    /// The runs go on meanwhile, and count all the same.
    #[tokio::test(start_paused = true)]
    async fn plugins_hear_a_tab_until_it_ends_for_them() {
        let (plugins, probe) = probed_event_handle();
        let script = vec![Turn::Text(REPLY), Turn::Text(REPLY)];
        let mut rig = rig_heard_by(plugins, script);
        let feed = rig.attached.plugins.clone();

        let heard = rig.heard(&probe, FIRST).await;
        assert_eq!(heard, ["TurnStart", "TurnComplete", "TurnEnd"]);
        assert_eq!(feed.runs_ended(), 1);

        feed.silence();
        assert!(rig.heard(&probe, SECOND).await.is_empty());
        assert_eq!(feed.runs_ended(), 2);
    }

    /// The first run waits for its prompt slots until the probe reads that, so the second
    /// prompt is there before the model answers. It runs once the host has it.
    #[tokio::test(start_paused = true)]
    async fn a_run_takes_no_prompt_its_host_has_not_heard_of() {
        let (plugins, probe) = probed_event_handle();
        let script = vec![Turn::Text(REPLY), Turn::Text(REPLY)];
        let mut rig = rig_heard_by(plugins, script);
        drop(rig.attached.session.post_all(vec![prompt(FIRST)]));
        sleep(A_WHILE).await;

        let (requests, mut unheard) = unbounded_channel();
        let host = mem::replace(&mut rig.attached.session.requests, requests);
        drop(rig.attached.session.post_all(vec![prompt(SECOND)]));
        let mut view = SessionView::default();
        rig.run_heard(&probe, &mut view).await;
        let ran = |view: &SessionView| -> Vec<RunCause> {
            view.root.runs.iter().map(|run| run.cause.clone()).collect()
        };
        let [first, second] = [FIRST, SECOND].map(|key| RunCause::Prompt {
            items: vec![QueueItemId(key.into())],
        });
        assert_eq!(ran(&view), slice::from_ref(&first), "{TOOK_UNHEARD}");

        assert!(host.send(unheard.try_recv().unwrap()).is_ok());
        rig.run_heard(&probe, &mut view).await;
        assert_eq!(ran(&view), [first, second]);
    }

    /// The agent of a session taken back may go on for as long as it likes. The next
    /// host has the session to itself.
    #[test_case(true ; "by_its_tab")]
    #[test_case(false ; "with_all_the_tabs_left")]
    #[tokio::test]
    async fn a_sealed_recorder_ignores_a_late_agent(by_tab: bool) {
        let mut rig = rig(vec![Turn::Stall(REPLY)]);
        rig.work(false).await;
        if by_tab {
            drop(rig.attached.saved.take().unwrap());
        } else {
            rig.host.seal_sessions();
        }
        rig.writer.flush().await;
        let (stored, claim) = StoredSession::claim_and_load(rig.id, &rig.storage).expect(HELD_ON);
        assert_eq!(stored.messages().len(), 1);
        let left = rig.file();

        rig.end().await;
        rig.writer.flush().await;
        assert_eq!(rig.file(), left, "{WROTE_LATE}");
        drop(claim);
    }

    /// The host refuses it, and the tab that sent it may be gone by then.
    #[tokio::test]
    async fn a_prompt_sent_as_the_session_ends_stays_queued() {
        let mut rig = rig(vec![Turn::Stall(REPLY)]);
        rig.work(false).await;
        rig.send(REPLY, Command::EndInput).await.unwrap();
        let Attached {
            session,
            saved,
            mut events,
            ..
        } = rig.attached;
        let (key, command) = prompt(SECOND);
        let refused = session.post(key, command);
        saved.leave(Leaving {
            sent: vec![(QueueItemId(SECOND.into()), SECOND.into())],
            ..Leaving::default()
        });
        assert!(matches!(refused.await, Err(ApiError::Ended { .. })));
        drop(rig.teardown);
        while events.events.next().await.is_some() {}
        let queued = saved.take().unwrap().session.meta.queued_messages.clone();
        assert_eq!(queued, [SECOND]);
    }

    /// Its own client hears that and still has it, so the tab must not run it as its own.
    #[tokio::test]
    async fn a_refused_prompt_of_another_client_is_not_the_tabs_to_keep() {
        let mut rig = rig(vec![Turn::Stall(REPLY)]);
        rig.work(false).await;
        let other = SubscribeRequest {
            session: rig.attached.session.info.id.clone(),
            subscriber: subscriber(),
            resume: None,
            rebind: None,
        };
        let api = rig.host.api();
        let other = api.subscribe(other).await.unwrap();
        rig.send(REPLY, Command::EndInput).await.unwrap();
        let (key, command) = prompt(SECOND);
        let refused = api.send(&other.id, key, command).await;
        assert!(matches!(refused, Err(ApiError::Ended { .. })));

        let Attached {
            saved, mut events, ..
        } = rig.attached;
        drop(rig.teardown);
        while events.events.next().await.is_some() {}
        let queued = saved.take().unwrap().session.meta.queued_messages.clone();
        assert!(queued.is_empty(), "{queued:?}");
    }

    /// Once nobody holds it any more it can open again, with all it ended with. One its
    /// user only looked at keeps its file to the byte, the newer build's records in it.
    #[tokio::test]
    async fn a_session_only_looked_at_keeps_its_bytes() {
        let mut rig = rig(vec![Turn::Text(REPLY)]);
        rig.work(true).await;
        rig.attached.saved.leave(Leaving {
            draft: Some(Draft {
                text: SECOND.into(),
                writers: None,
            }),
            ..Leaving::default()
        });
        rig.end().await;
        rig.attached.saved = Recorder::default();

        let (stored, claim) = StoredSession::claim_and_load(rig.id, &rig.storage).expect(HELD_ON);
        assert_eq!(stored.messages().len(), 2);
        assert_eq!(stored.meta.input_draft.as_deref(), Some(SECOND));
        let left = rig.file();
        let (mut looked_at, teardown) =
            request(claim, Arc::new(stored), Vec::new(), &rig.permissions);
        looked_at.is_on_disk = true;
        looked_at.config.thinking = Some(StoredThinking::Adaptive.to_string());
        rig.attached = rig.host.attach(looked_at);
        rig.teardown = teardown;
        rig.end().await;

        assert_eq!(rig.file(), left);
        let taken = rig.attached.saved.take().unwrap();
        assert!(taken.is_on_disk);
        let stored = taken.session.meta.thinking;
        assert_eq!(stored, Some(StoredThinking::Adaptive));
    }

    /// Both would write one file.
    #[tokio::test]
    #[should_panic(expected = "two open recorders")]
    async fn a_session_has_one_open_recorder() {
        let rig = rig(Vec::new());
        rig.host.note_recorder(rig.id, &rig.attached.saved);
    }

    /// The frontend goes before it hears of it. A level its user picked since is newer.
    #[test_case(false, false, StoredThinking::Adaptive ; "of_another_client")]
    #[test_case(true, false, PICKED ; "the_frontend_picked_one_since")]
    #[test_case(false, true, StoredThinking::Adaptive ; "of_another_client_as_the_agent_died")]
    #[tokio::test]
    async fn the_level_set_last_is_stored(is_picked: bool, is_dead: bool, stored: StoredThinking) {
        let mut rig = rig(vec![Turn::Text(REPLY)]);
        rig.work(true).await;
        let other = SubscribeRequest {
            session: rig.attached.session.info.id.clone(),
            subscriber: subscriber(),
            resume: None,
            rebind: None,
        };
        let api = rig.host.api();
        let other = api.subscribe(other).await.unwrap();
        let change = ConfigChange::Thinking {
            thinking: Some(StoredThinking::Adaptive.to_string()),
        };
        let sent = api.send(
            &other.id,
            CommandKey(SECOND.into()),
            Command::Config { change },
        );
        assert_eq!(sent.await, Ok(CommandAck::Accepted));
        if is_dead {
            rig.attached.saved.close();
        }

        let picked = ConfigChange::Thinking {
            thinking: Some(PICKED.to_string()),
        };
        rig.attached.saved.leave(Leaving {
            changes: is_picked.then_some(picked).into_iter().collect(),
            ..Leaving::default()
        });
        let meta = &rig.attached.saved.take().unwrap().session.meta;
        assert_eq!(meta.thinking, Some(stored));
        assert!(meta.thinking_explicit);
    }

    /// `named` are the models `provider.models` has a level for, and `default` is the level
    /// of the rest. A prompt right behind the switch runs on the level the host settled,
    /// whatever its frontend showed as it built it.
    #[test_case(&[OTHER_MODEL], None, false, NAMED ; "as_named_for_the_model")]
    #[test_case(&[OTHER_MODEL], None, true, PICKED ; "a_pick_stays")]
    #[test_case(&[FIRST_MODEL], Some(DEFAULT), false, DEFAULT ; "back_to_the_default")]
    #[test_case(&[FIRST_MODEL], None, false, PICKED ; "with_nothing_to_go_back_to")]
    #[test_case(&[], Some(DEFAULT), false, PICKED ; "no_model_is_named")]
    #[tokio::test(start_paused = true)]
    async fn the_host_settles_the_level_of_a_switch(
        named: &[&str],
        default: Option<StoredThinking>,
        is_picked: bool,
        expected: StoredThinking,
    ) {
        let named = named.iter().map(|spec| {
            let entry = ModelDefaults {
                thinking: Some(NAMED),
                context_window: None,
            };
            ((*spec).to_owned(), entry)
        });
        install_model_settings(None, named.collect());
        let mut rig = rig(Vec::new());
        rig.host.stack.defaults.thinking = default;
        let Taken {
            mut session, claim, ..
        } = rig.attached.saved.take().unwrap();
        assert_eq!(session.model, FIRST_MODEL);
        Arc::make_mut(&mut session).meta.thinking_explicit = is_picked;
        let script = vec![Turn::Text(REPLY)];
        let (mut request, teardown) = request(claim, session, script, &rig.permissions);
        request.config.thinking = Some(PICKED.to_string());
        let mut new = rig.host.attach(request);

        let change = ConfigChange::Model {
            model: OTHER_MODEL.into(),
        };
        let switch = Command::Config { change };
        let sent = new.session.post(CommandKey(FIRST.into()), switch);
        drop(new.session.post_all(vec![prompt(SECOND)]));
        sent.await.unwrap();
        let mut view = SessionView::default();
        run_ended(&mut new.events, &mut view).await;

        let level = view.config.unwrap().thinking;
        assert_eq!(level, Some(expected.to_string()));
        let seed = AgentSeed::live(rig.id).unwrap();
        assert_eq!(seed.chat_opts().thinking, expected.into());
        drop(teardown);
    }

    /// The tab reads no plan itself.
    #[tokio::test(start_paused = true)]
    async fn a_tab_is_offered_its_plan() {
        let rig = rig(vec![Turn::Text(REPLY)]);
        let path = rig.state.path().join(PLAN);
        fs::write(&path, REPLY).unwrap();
        let mode = Mode::Plan {
            path: Some(path.clone()),
        };
        let shown = PlanFile { path, shown: true };
        let input = PromptInput {
            text: REPLY.into(),
            images: Vec::new(),
        };
        let commands = [
            Command::Config {
                change: ConfigChange::Mode { mode },
            },
            Command::Prompt { input },
        ];
        for (nth, command) in commands.into_iter().enumerate() {
            rig.send(&format!("k-{nth}"), command).await.unwrap();
        }
        let mut events = rig.attached.events;
        let mut view = SessionView::default();
        run_ended(&mut events, &mut view).await;
        sleep(A_WHILE).await;
        while let Some(Some(told)) = events.events.next().now_or_never() {
            view.apply(&told);
        }
        assert_eq!(view.plan_file, Some(shown));
        let text = REPLY.into();
        assert_eq!(view.plan_offer, PlanOffer::Open { text });
        drop(rig.teardown);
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
