//! Sessions an in-process frontend still keeps in part: the TUI, until WP15
//! moves the rest onto the host. The host builds what they run on from one
//! stack, so the frontend changes models and settings with commands, and
//! never builds a provider or starts a process itself.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use maki_agent::headless::{AttachedParams, Connector, PromptSlots};
use maki_agent::mcp;
use maki_agent::mcp::oauth::{self, Interaction};
use maki_agent::permissions::PermissionManager;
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
use super::{
    HostParams, Hosted, LocalHost, LocalSession, Registration, agent_mode, chat_options,
    opened_history, usage_log, with_plan_file,
};
use crate::persist::Recorder;
use crate::runtime::SessionRuntime;
use crate::services::commands::SessionCommands;

/// What every session a frontend attaches runs on, built once from the
/// process's config.
pub struct AttachedStack {
    pub config: AgentConfig,
    pub tool_output_lines: ToolOutputLines,
    /// Each tab forks its own, so session rules stay per session.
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
    /// The tab's own, which outlive the session until WP15 moves the session
    /// rules onto the host.
    pub permissions: Arc<PermissionManager>,
    /// What the session's models connect through, `None` for the providers
    /// the process registered.
    pub connector: Option<Arc<dyn Connector>>,
    pub mailbox: SessionMailbox,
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
    /// The project the session's rounds are billed in. The frontend changes it
    /// as its user moves on.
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
        let AttachRequest {
            session: session_ref,
            model,
            config,
            permissions,
            connector,
            mailbox,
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
        let history = History::new(opened_history(transcript, session_ref.id()))
            .with_call_ids(call_ids)
            .with_frame(frame)
            .with_mirror(Arc::clone(&mirror))
            .reporting_to(EventSender::new(events.clone(), runs_from));
        let prefix = history.as_slice().to_vec();
        let usage = usage_log(&host.params.storage, session_ref.id(), usage_cwd);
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
        let steering = runtime.steering();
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
            storage: host.params.storage.clone(),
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
            inputs_name_runs: true,
            recorder: Recorder::default(),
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
            },
            events: subscription,
            feed,
        }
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
