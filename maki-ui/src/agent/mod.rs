mod host;
#[cfg(test)]
mod model;
mod port;
mod remote;
mod settings;
pub(crate) mod shared_queue;

#[cfg(test)]
use std::env;
#[cfg(test)]
use std::mem;
#[cfg(test)]
use std::panic::resume_unwind;
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

#[cfg(test)]
use arc_swap::ArcSwap;
#[cfg(test)]
use futures::FutureExt;
#[cfg(test)]
use futures::future::maybe_done;
#[cfg(test)]
use maki_agent::agent::publish_live_history;
#[cfg(test)]
use maki_agent::channel::try_recv;
#[cfg(test)]
use maki_agent::headless::Connector;
#[cfg(test)]
use maki_agent::permissions::PermissionManager;
#[cfg(test)]
use maki_agent::{CancelToken, CancelTrigger, HistorySnapshot, SessionMailbox, SharedMessages};
#[cfg(test)]
use maki_lua::EventHandle;
use maki_protocol::{AskKinds, ClientInfo, ClientKind, Subscriber};
#[cfg(test)]
use maki_protocol::{ConfigChange, SessionConfig, UiAnswer, UiCallId, UiInput};
#[cfg(test)]
use maki_providers::Model;
#[cfg(test)]
use maki_server::persist::Recorder;
#[cfg(test)]
use maki_server::{AttachRequest, Attached, AttachingHost, PluginFeed};
#[cfg(test)]
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
#[cfg(test)]
use tokio_util::task::AbortOnDropHandle;
#[cfg(test)]
use tracing::{info, warn};

#[cfg(test)]
use crate::OpenSession;
use crate::app::App;

#[cfg(test)]
use self::host::TabHost;
pub(crate) use self::host::{HostUpdate, NotTaken, Resync, Told};
pub(crate) use self::remote::{Left, RemoteTab, Unanswered};
#[cfg(test)]
use self::settings::Said;
pub(crate) use self::settings::{DRAFT_GAP, Kept, apply_change};
pub(crate) use self::shared_queue::{QueuedMessage, TabQueue};

const CLIENT_NAME: &str = "maki";
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// What every session a tab attaches shares. The host owns the stack they
/// run on, so another session takes these as they are. Only the model of the tabs still
/// attaches any, like all behind `#[cfg(test)]` here.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct AgentDeps {
    pub(crate) host: Arc<AttachingHost>,
    /// What the tab's sessions connect their models through, `None` for the
    /// providers the process registered.
    pub(crate) connector: Option<Arc<dyn Connector>>,
}

/// What a tab starts its session on: the session with the right to write it, and the
/// settings the tab shows. The host takes all of it over from there.
#[cfg(test)]
pub(crate) struct TabStart {
    pub(crate) open: OpenSession,
    /// As the catalog has it, before the session's cap.
    pub(crate) model: Model,
    pub(crate) config: SessionConfig,
    pub(crate) permissions: Arc<PermissionManager>,
}

#[cfg(test)]
impl TabStart {
    pub(crate) fn of(app: &App, open: OpenSession) -> Self {
        Self {
            open,
            model: app.state.catalog_model().clone(),
            config: app.session_config(),
            permissions: Arc::clone(&app.permissions),
        }
    }
}

/// The tab's session on the host. What the tab asks of it (`queue`) goes
/// out per session, so an old one can never take new input, and what it says
/// comes on `host_rx`, so the tab hears no other.
#[cfg(test)]
pub(crate) struct TabSession {
    /// All the host tells the tab, in order: every event of the session, and
    /// right behind it what the tab has to do about it.
    pub(crate) host_rx: UnboundedReceiver<HostUpdate>,
    pub(crate) history: SharedMessages,
    pub(crate) deps: AgentDeps,
    /// The tab's intents for the host: prompts, removals, rewinds and Esc,
    /// which is a watermark on the tab's run ids, and its settings.
    pub(crate) queue: TabQueue,
    /// Ends the session, which Esc never does. Dropping it does too.
    teardown: CancelTrigger,
    mailbox: SessionMailbox,
    /// The session as the host stores it.
    saved: Recorder,
    plugins: PluginFeed,
    task: AbortOnDropHandle<()>,
    /// The tasks of the sessions the tab left. Each ends once its host wrote how the
    /// session ended.
    leaving: Vec<AbortOnDropHandle<()>>,
}

#[cfg(test)]
impl TabSession {
    /// Only the tab's host task lives here, see [`AgentDeps`].
    pub(crate) fn open(start: TabStart, lua_handle: EventHandle, deps: AgentDeps) -> Self {
        attach_session(start, lua_handle, deps)
    }

    pub(crate) fn apply_to_app(&self, app: &mut App) {
        app.mailbox = Some(self.mailbox.clone());
        app.shared_history = Some(Arc::clone(&self.history));
        app.show_saved(self.saved.clone());
        app.plugins = self.plugins.clone();
        app.queue.set_shared(self.queue.clone());
    }

    /// Draws the session as its host opened it, right behind [`Self::apply_to_app`].
    pub(crate) fn show_opened(&mut self, app: &mut App) {
        if let Ok(HostUpdate::Resync(told)) = try_recv(&mut self.host_rx) {
            app.show_opened(told);
        }
    }

    /// Another session or shutdown: this session is done, whatever it was
    /// in the middle of. What is still queued stays queued for the session
    /// file, see [`TabQueue::close`]. The host stores the session as it ends,
    /// and only then does its task end.
    pub(crate) fn cancel_all(&self) {
        self.queue.close();
        self.teardown.handle().fire();
    }

    pub(crate) fn mailbox(&self) -> &SessionMailbox {
        &self.mailbox
    }

    /// The tab took another session, which runs on the host from here on, on the app's settings,
    /// permissions and Lua handle, and the one it had ends. It goes with `SessionTab::attach`,
    /// which nobody calls any more.
    pub(crate) fn attach_for(&mut self, asked: Option<UiCallId>, open: OpenSession, app: &mut App) {
        // The session before takes nothing more. Its runs stay below those of the next, so an
        // Esc meant for that one covers nothing here. Both live here so no caller can swap
        // without them.
        self.queue.close();
        app.run_id = app.queue_run() + 1;
        let new = attach_session(
            TabStart::of(app, open),
            app.lua_event_handle.clone(),
            self.deps.clone(),
        );
        let old = mem::replace(self, new);
        // Repoint the app at the new queue before the restored items go in,
        // so they land where the new host serves them.
        self.apply_to_app(app);
        self.show_opened(app);
        app.flush_restored_queue();
        if let Some(call) = asked {
            let answer = UiAnswer::Done;
            old.queue.tell_ui(UiInput::Reply { call, answer });
        }
        old.cancel_all();
        let Self { task, leaving, .. } = old;
        self.leaving = leaving;
        self.leaving.push(task);
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    /// Hand back the host task, dropping every channel so the runtime can
    /// wind down. What the tab left before and still writes is waited for too.
    pub(crate) fn into_task(self) -> AbortOnDropHandle<()> {
        let Self { task, leaving, .. } = self;
        AbortOnDropHandle::new(tokio::spawn(async move {
            let ended = task.await;
            for left in leaving {
                if let Err(error) = left.await {
                    warn!(%error, "the host task of a session the tab left failed");
                }
            }
            if let Err(error) = ended
                && error.is_panic()
            {
                resume_unwind(error.into_panic());
            }
        }))
    }
}

impl TabQueue {
    /// The tab shows the host's settings under its own changes the host has
    /// not shown yet, and the host announced new ones or refused a change.
    pub(crate) fn follow_config(&self, app: &mut App) {
        if let Some(shown) = self.shown_config()
            && shown != app.session_config()
        {
            self.sync_kept(app.kept(), DRAFT_GAP);
            app.show_config(&shown);
            self.adopted_plan(app.kept().plan);
        }
    }
}

/// Wait for every agent task under one shared timeout, not one per task. A
/// task that panicked was logged when it did, and the shutdown after this
/// still has to run, so it only ends its own wait.
#[cfg(test)]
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
/// returns, so nobody reads a session that is not there yet.
#[cfg(test)]
fn attach_session(start: TabStart, lua_handle: EventHandle, deps: AgentDeps) -> TabSession {
    let TabStart {
        open:
            OpenSession {
                session,
                claim,
                is_on_disk,
            },
        model,
        config,
        permissions,
    } = start;
    let id = claim.id();
    let said = Said::starting(&session.meta).holding_wakes();
    // Seeded empty, as the host publishes the real snapshot before any handle
    // escapes.
    let mirror: SharedMessages = Arc::new(ArcSwap::from_pointee(HistorySnapshot::default()));
    publish_live_history(id, &mirror);
    let mailbox = SessionMailbox::register(id);
    let (teardown, stop) = CancelToken::new();
    let Attached {
        session,
        events,
        saved,
        plugins,
    } = deps.host.attach(AttachRequest {
        claim,
        stored: Arc::new(session),
        is_on_disk,
        model,
        config: config.clone(),
        permissions,
        connector: deps.connector.clone(),
        mailbox: mailbox.clone(),
        mirror: Arc::clone(&mirror),
        plugins: lua_handle,
        stop,
        cwd: env::current_dir().unwrap_or_default(),
        subscriber: tui_subscriber(),
    });
    let session = Arc::new(session);
    let (queue, queue_feed, posted) = shared_queue::queue(Some(shared_queue::Start {
        host: Arc::clone(&session) as _,
        config,
        said,
    }));
    let (updates, host_rx) = unbounded_channel();
    let host = TabHost::new(saved.clone(), (queue_feed, posted), updates);
    let mut serving = Box::pin(maybe_done(async move {
        host.serve(session, events).await;
    }));
    // The host has its catch-up ready, so the first step reads all of it, and the tab has the
    // session ahead of its first frame, see [`TabSession::show_opened`].
    let _ = (&mut serving).now_or_never();
    let task = AbortOnDropHandle::new(tokio::spawn(serving));

    TabSession {
        host_rx,
        history: mirror,
        deps,
        queue,
        teardown,
        mailbox,
        saved,
        plugins,
        task,
        leaving: Vec::new(),
    }
}

/// The TUI attends every ask its runs raise, so none waits out
/// `unattended_asks` while the user is there to answer it.
fn tui_subscriber() -> Subscriber {
    Subscriber {
        asks: AskKinds {
            permission: true,
            question: true,
            auth: true,
        },
        client: ClientInfo {
            name: CLIENT_NAME.into(),
            version: CLIENT_VERSION.into(),
            kind: ClientKind::Tui,
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    mod background_e2e;
    mod driver_e2e;
    mod harness;
    #[cfg(unix)]
    mod shell_e2e;

    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::panic::panic_any;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Instant;

    use crossterm::event::KeyCode;
    use futures::StreamExt;
    use maki_agent::live_session::BACKGROUND_PLAN_WRITE_DENIED;
    use maki_agent::permissions::LOGIN_RETRY;
    use maki_agent::{
        AgentConfig, AgentEvent, AgentSeed, BufferSnapshot, Envelope, HostPrompt, SessionControl,
        SubagentInfo, ToolOutputLines,
    };
    use maki_config::SessionDefaults;
    use maki_config::project::TrustState;
    use maki_lua::agent_autocmd::HostEvent;
    use maki_lua::test_support::{
        BundledLoad, load_source_as_bundled, runtime, wait_next, wait_reply,
    };
    use maki_lua::{MoveOutcome, UiAction};
    use maki_protocol::{
        Ask, CancelTarget, Command, Cursor, CursorSide, Image, MessageId, Mode as SessionMode,
        OpenSession, PromptInput, QueuedWork, QuotaState, RunCause, SessionApi, SessionEvent,
        SessionView, SubscriptionId, ToolCallId,
    };
    use maki_providers::provider::{BoxFuture, Provider};
    use maki_providers::{
        AgentError, ContentBlock, ImageMediaType, ImageSource, Message, ModelInfo, ProviderEvent,
        RequestOptions, StreamResponse, Timeouts, TokenUsage,
    };
    use maki_server::{AttachedStack, HostParams, HostSettings, LocalHost};
    use maki_storage::StateDir;
    use maki_storage::id::{MakiId, SessionRef};
    use maki_storage::sessions::StoredEffect;
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::sync::Mutex as AsyncMutex;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::oneshot;
    use tokio::task::yield_now;
    use tokio::time::timeout;

    use self::harness::{CWD, Hosted, Step, World, answer, call};
    use super::model::{KNOWN_MODEL, new_session, phone_request, resume};
    use super::shared_queue::{QueuedInput, Work, mint_key};
    use super::*;
    use crate::app::mode::PlanState;
    use crate::app::tasks::TaskStatus;
    use crate::app::tests::{
        MOVED_ID, RESEARCH_NAME, SLOW_TOOL, WORK_BESIDE, cancel_app, drawn_chats, enter_runtime,
        moved_done, store_work_beside, subagent_info, test_app, test_permissions, tool_start,
        whole_tasks,
    };
    use crate::app::{AUTH_EXPIRED_MSG, Mode, Msg, Notification, QueuedMessage, SubmitOutcome};
    use crate::chat::Chat;
    use crate::components::command::ParsedCommand;
    use crate::components::keybindings::key as bound;
    use crate::components::rewind_picker::RewindEntry;
    use crate::components::{Action, DisplayRole, ExitRequest, Status, key};
    use crate::event_loop::{RunNotificationState, SessionStatus, follow_host};
    use crate::{AppSession, OpenSession as StoredTab};

    const LONG_TIMEOUT: Duration = Duration::from_secs(60);
    const SHORT_TIMEOUT: Duration = Duration::from_millis(50);
    const PROBE_TEXT: &str = "probe-through-old-sender";
    const RESTORED_TEXT: &str = "restored-queued-message";
    const RESUMED_HISTORY_TEXT: &str = "resumed-conversation";
    const SPEC_B: &str = "anthropic/claude-opus-4-20250514";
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
maki.api.register_tool({
  name = "helper_probe",
  description = "Asks a subagent and can move to the background",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  handler = function(_, ctx)
    local buf = maki.ui.buf()
    buf:set_lines({ "asking around" })
    ctx:live_buf(buf)
    ctx:on_background(function() return "still asking" end)
    local helper = assert(maki.agent.session(ctx, { name = "Helper" }))
    local reply = assert(helper:prompt("look around"))
    helper:close()
    return reply.text
  end,
})
"#;
    const STUCK_TOOL: &str = "stuck_probe";
    const STUCK_CALL: &str = "toolu_stuck";
    const LISTENER_SOURCE: &str = r#"
maki.api.register_tool({
  name = "stuck_probe",
  description = "Never answers",
  schema = { type = "object", properties = {} },
  handler = function()
    maki.async.sleep(1000 * 60 * 60)
  end,
})
local events = {
  "TurnStart", "TurnComplete", "TurnEnd", "TurnError", "ToolStart", "ToolDone", "SessionReset",
}
maki.api.create_autocmd(events, { callback = function(ev)
  local data = ev.data
  local said = { data.session_id, ev.event }
  for _, key in ipairs({ "text", "reason", "tool_id", "tool" }) do
    said[#said + 1] = data[key]
  end
  if data.is_error then
    said[#said + 1] = "is_error"
  end
  maki.ui.flash(table.concat(said, " "))
end })
"#;
    const GUARDED_TOOL: &str = "guarded_probe";
    const GUARDED_CALL: &str = "toolu_guarded";
    const GUARDED_SOURCE: &str = r#"
maki.api.register_tool({
  name = "guarded_probe",
  description = "Asks before it answers",
  schema = { type = "object", properties = { target = { type = "string", required = true } } },
  permission = "run",
  permission_scopes = "target",
  handler = function()
    return "done"
  end,
})
"#;
    const DRAFT: &str = "half a thought";
    const PHONE_DRAFT: &str = "typed on the phone";
    const PHONE_TITLE: &str = "named on the phone";
    const NAMED: &str = "named in the tab";
    const OWN_RULES: &str = "a session keeps the rules its own user gave it";
    const ANSWERS_BACK: &str = "a tab must not answer what another client set";
    const HELPER_TOOL: &str = "helper_probe";
    const HELPER_CALL: &str = "toolu_helper";
    const HELPER_ANSWER: &str = "nothing in the attic";
    const HELPER_BODY: &str = "asking around";
    const TASK_PLUGIN: &str = "task";
    const TASK_SOURCE: &str = include_str!("../../../plugins/task/init.lua");
    const TASK_CALL: &str = "toolu_task";
    const RECORDER_TOOL: &str = "recording-provider";
    const TURN_OVER: &str = "model recorded, nothing left to stream";
    const NO_CALL: &str = "the agent never reached the provider";
    const GATE_CLOSED: &str = "the in-flight call is no longer waiting to be released";
    const NEVER_REACHED_IT: &str = "what the user typed never reached the subagent";
    const LOST_ID: &str = "toolu_lost_on_exit";
    const NOT_LET_GO: &str = "the host still holds the session it let go of";
    const ALLOW_ONCE_KEY: char = 'y';
    const HEARD_LATE: &str = "a session said something behind its end";
    const NOT_ANSWERED: &str = "the user's answer never reached the subagent";
    const AGENT_PANIC: &str = "agent loop panicked";
    const OTHER_TAB_MOVED: &str = "a switch in one tab must not move another tab's model";
    const SWITCH_IN_FLIGHT: &str = "a switch posted mid-flight must still land on the next turn";
    const HOST_SILENT: &str = "the host never told what the test waits for";
    const PHONE: &str = "phone";
    const NO_REPLY_LEFT: &str = "the model was asked for more replies than the test has";
    const LOGIN_LAPSED: &str = "the token expired";
    const UNAUTHORIZED: u16 = 401;
    const READS_IDLE: &str = "the tab reads as idle while the session works";
    const NO_OUTPUT: &str = "the call ended with an output";
    const NOTHING_TO_STOP: &str = "no host update here ends a task";
    const NOT_HEARD: &str = "plugins never heard what the test waits for";
    const NEVER_FELL_BEHIND: &str = "the test needs a tab the host's log left behind";
    const NOT_ASKED_TO_CUT: &str = "the tab asks the host for one cut";
    /// No room for one live event, so every event drops the tab's stream.
    const NO_FEED_ROOM: usize = 0;

    /// Answers in order, streaming each reply first.
    struct Replies {
        texts: Mutex<VecDeque<&'static str>>,
        /// The first request finds the login expired.
        lapsed: AtomicBool,
    }

    impl Replies {
        const INPUT: u64 = 1_000;

        fn of(texts: &[&'static str]) -> Self {
            Self {
                texts: Mutex::new(texts.iter().copied().collect()),
                lapsed: AtomicBool::new(false),
            }
        }
    }

    impl Provider for Replies {
        fn stream_message<'a>(
            &'a self,
            _model: &'a Model,
            _messages: &'a [Message],
            _system: &'a str,
            _tools: &'a serde_json::Value,
            event_tx: &'a UnboundedSender<ProviderEvent>,
            _opts: RequestOptions,
            _session_id: Option<&'a SessionRef>,
        ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
            Box::pin(async move {
                if self.lapsed.swap(false, Ordering::SeqCst) {
                    return Err(AgentError::Api {
                        status: UNAUTHORIZED,
                        message: LOGIN_LAPSED.into(),
                        retry_after: None,
                        retry_refused: false,
                        uncapped: false,
                    });
                }
                let text = self.texts.lock().unwrap().pop_front().expect(NO_REPLY_LEFT);
                let _ = event_tx.send(ProviderEvent::TextDelta { text: text.into() });
                Ok(StreamResponse {
                    usage: TokenUsage {
                        input: Self::INPUT,
                        ..TokenUsage::default()
                    },
                    ..answer(text)
                })
            })
        }

        fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
    }

    /// Never answers, so a run on it only ends by a cancel.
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

    /// For the tabs the event loop still attaches. Spawns the host's tasks, so it needs a
    /// runtime.
    pub(crate) fn test_deps() -> AgentDeps {
        deps_on(HostParams::attached(StateDir::from_path(env::temp_dir())))
    }

    pub(crate) fn deps_on(params: HostParams) -> AgentDeps {
        let stack = AttachedStack {
            config: AgentConfig::default(),
            tool_output_lines: ToolOutputLines::default(),
            permissions: test_permissions(false),
            trust: TrustState::Inert,
            mcp: None,
            mcp_error: None,
            timeouts: Timeouts::default(),
            model_policy: Arc::default(),
            defaults: SessionDefaults::default(),
            host_prompt: HostPrompt::default(),
            commands: Arc::default(),
        };
        AgentDeps {
            host: Arc::new(AttachingHost::new(params, stack)),
            connector: None,
        }
    }

    /// A tab on a host without plugins, whose model is `provider`.
    fn hosted(provider: impl Provider + 'static, settings: HostSettings) -> Hosted {
        let plugins = EventHandle::disconnected_for_test();
        Hosted::on(Arc::new(provider), plugins, settings)
    }

    /// The same, and the model never answers.
    fn stub() -> Hosted {
        hosted(StubProvider, HostSettings::default())
    }

    /// Every event drops the stream of the tab, and the log keeps none.
    fn without_a_feed() -> HostSettings {
        HostSettings {
            feed_capacity: NO_FEED_ROOM,
            retained_events: 0,
            ..HostSettings::default()
        }
    }

    /// Reports which model the agent handed it, then ends the turn with a
    /// non-retryable error so no stream has to be faked. `gate` parks a call in
    /// flight until the test lets it go, one permit per call.
    struct RecordingProvider {
        calls: Sender<String>,
        gate: AsyncMutex<UnboundedReceiver<()>>,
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
            let spec = model.spec();
            Box::pin(async move {
                let _ = self.calls.send(spec);
                self.gate.lock().await.recv().await.expect(GATE_CLOSED);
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

    fn gated(settings: HostSettings) -> (Hosted, Receiver<String>, UnboundedSender<()>) {
        let (calls, reported) = channel();
        let (release, gate) = unbounded_channel();
        let provider = RecordingProvider {
            calls,
            gate: AsyncMutex::new(gate),
        };
        (hosted(provider, settings), reported, release)
    }

    fn push_prompt(handles: &Hosted, run_id: u64, text: &str) {
        handles.tab.queue.push(QueuedInput {
            work: Work::Prompt(QueuedMessage {
                text: text.into(),
                images: Vec::new(),
            }),
            run_id,
            displayed: true,
        });
    }

    /// The request in flight stays on the model it started with, and the next run is on the
    /// switch. No run of another tab is.
    #[test]
    fn a_model_switch_is_for_the_next_run_of_its_own_tab() {
        let _runtime = enter_runtime();
        let (mut switched, reported, release) = gated(HostSettings::default());
        let mut other = switched.beside(new_session(None, CWD.into()));

        push_prompt(&switched, 1, FIRST_PROMPT);
        let in_flight = reported.recv_timeout(LONG_TIMEOUT).expect(NO_CALL);
        let model = SPEC_B.to_owned();
        switched.tab.queue.change(ConfigChange::Model { model });
        release.send(()).expect(GATE_CLOSED);
        told_until(&mut switched, is_drained(1));
        assert_eq!(in_flight, KNOWN_MODEL);

        for (tab, spec, why) in [
            (&mut switched, SPEC_B, SWITCH_IN_FLIGHT),
            (&mut other, KNOWN_MODEL, OTHER_TAB_MOVED),
        ] {
            push_prompt(tab, 2, SECOND_PROMPT);
            let asked = reported.recv_timeout(LONG_TIMEOUT).expect(NO_CALL);
            release.send(()).expect(GATE_CLOSED);
            told_until(tab, is_drained(2));
            assert_eq!(asked, spec, "{why}");
        }
    }

    /// Lua keeps senders of a session until it collects them. The session ends all the
    /// same, behind all it said, and its tab with it. What comes later reaches nobody.
    #[test]
    fn a_tab_ends_with_the_events_of_its_session() {
        let _runtime = enter_runtime();
        let mut handles = stub();
        let kept = handles.stream();
        let say = |text: &str| kept.send(AgentEvent::Notice { text: text.into() });
        say(FIRST_ANSWER).unwrap();
        let closes = handles.host.close(handles.id());
        runtime().block_on(closes).expect(NOT_LET_GO);

        let ends = |event: &SessionEvent| matches!(event, SessionEvent::SessionEnded { .. });
        let told = told_until(&mut handles, |update| is_told(update, ends));
        let _ = say(LAST_ANSWER);
        assert!(told.iter().any(|update| is_noticed(update, FIRST_ANSWER)));

        while let Some(update) = wait_next(&mut handles.tab.host_rx, LONG_TIMEOUT) {
            assert!(!is_noticed(&update, LAST_ANSWER), "{HEARD_LATE}");
        }
        assert!(handles.tab.host_rx.is_closed(), "{NOT_LET_GO}");
    }

    /// A quit cuts a blocking task as Esc does. Its error is the only place the
    /// model learns the resume id from, and it comes after the tab let go.
    #[test]
    fn a_quit_saves_the_resume_id_of_the_task_it_cuts() {
        let task = json!({ "description": RESEARCH_NAME, "prompt": SECOND_PROMPT });
        let steps = vec![Step::new(call(TASK_CALL, TASK_PLUGIN, task)), Step::stuck()];
        let mut world = World::start(ECHO_PLUGIN, ECHO_SOURCE, steps);
        let saved = TempDir::new().unwrap();
        let saved_in = saved.path().join(TASK_PLUGIN);
        // The subagent runs on the scripted model of its chat.
        let source = format!(
            "maki.agent.resolve_model = function() return {{}} end\n\
             maki.session.data_dir = function() return {saved_in:?} end\n{TASK_SOURCE}"
        );
        load_source_as_bundled(&world.host, TASK_PLUGIN, &source, BundledLoad::default()).unwrap();
        world.prompt(1, FIRST_PROMPT);
        world.next_request();
        assert_eq!(world.next_request().prompts(), [SECOND_PROMPT]);

        let quit = world.quit();

        let blocks = quit.saved.messages().iter().flat_map(|m| &m.content);
        let told = blocks.filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        });
        let told: Vec<&str> = told.collect();
        let resume = format!(r#"{{"resume":"{TASK_CALL}""#);
        assert!(told.len() == 1 && told[0].contains(&resume), "{told:?}");
    }

    /// The images of a reply, the usage on the last call's row and the answer a notification
    /// quotes come from what the run commits.
    #[test]
    fn a_run_draws_what_it_commits() {
        let mut calling = call(ECHO_CALL, ECHO_TOOL, json!({}));
        let image = picture();
        let content = &mut calling.message.content;
        content.insert(0, ContentBlock::image(image.clone()));
        let steps = [answer(FIRST_ANSWER), calling, answer(LAST_ANSWER)];
        let mut world = world(steps.map(Step::new));
        let mut app = world.handles.app();

        for (prompt, reply) in [(FIRST_PROMPT, FIRST_ANSWER), (SECOND_PROMPT, LAST_ANSWER)] {
            submit(&mut app, prompt, Vec::new());
            let said = told_until(&mut world.handles, is_drained(app.run_id));
            let mut notifications = take(&mut app, &world.handles, said);
            let response = Some(reply.to_owned());
            assert_eq!(
                notifications.reconcile(&SessionStatus::Idle),
                Some(Notification::TurnComplete { response })
            );
        }

        let chat = app.main_chat();
        let drawn: Vec<_> = (0..chat.message_count())
            .filter_map(|index| chat.message_at(index))
            .flat_map(|row| &row.images)
            .collect();
        assert_eq!(drawn, [&image]);
        assert!(chat.tool_turn_usage(ECHO_CALL).is_some());
    }

    /// All the tab is told up to the first update `is_last` picks.
    fn told_until(handles: &mut Hosted, is_last: impl Fn(&HostUpdate) -> bool) -> Vec<HostUpdate> {
        let mut told = Vec::new();
        loop {
            let update = wait_next(&mut handles.tab.host_rx, LONG_TIMEOUT).expect(HOST_SILENT);
            let last = is_last(&update);
            told.push(update);
            if last {
                return told;
            }
        }
    }

    fn is_drained(run_id: u64) -> impl Fn(&HostUpdate) -> bool {
        move |update| matches!(update, HostUpdate::Drained { run_id: ended } if *ended == Some(run_id))
    }

    fn is_told(update: &HostUpdate, pick: impl Fn(&SessionEvent) -> bool) -> bool {
        matches!(update, HostUpdate::Session(told) if pick(&told.event.event))
    }

    fn is_noticed(update: &HostUpdate, said: &str) -> bool {
        is_told(
            update,
            |event| matches!(event, SessionEvent::Notice { text } if text == said),
        )
    }

    /// The tab hears all of `told`, as in the event loop. Returns what it would
    /// notify of.
    fn take(app: &mut App, handles: &Hosted, told: Vec<HostUpdate>) -> RunNotificationState {
        let mut notifications = RunNotificationState::default();
        for update in told {
            let actions = follow_host(app, &handles.tab.queue, &mut notifications, update);
            assert!(actions.is_empty(), "{NOTHING_TO_STOP}");
        }
        app.main_chat().flush();
        notifications
    }

    /// Submits as the event loop does, at once or behind the run in flight.
    fn submit(app: &mut App, text: &str, images: Vec<ImageSource>) {
        let typed = QueuedMessage {
            text: text.into(),
            images,
        };
        let started = match app.submit_prompt(typed) {
            SubmitOutcome::Started(actions) => actions,
            SubmitOutcome::Queued => return,
            SubmitOutcome::Rejected(why) => panic!("{why}"),
        };
        for action in started {
            send_out(app, action);
        }
    }

    fn send_out(app: &mut App, action: Action) {
        if let Action::SendMessage(message) = action {
            app.send_started(message);
        }
    }

    /// Esc on the run the tab follows.
    fn esc(app: &mut App, handles: &Hosted) {
        let cut = app.queue_run();
        cancel_app(app);
        handles.tab.queue.cancel_through(cut);
    }

    #[derive(Debug, PartialEq)]
    struct Row {
        role: DisplayRole,
        text: String,
        images: usize,
        annotation: Option<String>,
        usage: Option<String>,
        body: Option<String>,
    }

    fn rows(app: &mut App) -> Vec<Row> {
        rows_of(app.main_chat())
    }

    fn rows_of(chat: &Chat) -> Vec<Row> {
        (0..chat.message_count())
            .filter_map(|index| chat.message_at(index))
            .map(|row| Row {
                role: row.role.clone(),
                text: row.text.clone(),
                images: row.images.len(),
                annotation: row.annotation.clone(),
                usage: row.turn_usage.clone(),
                body: row.render_snapshot.as_ref().map(BufferSnapshot::text),
            })
            .collect()
    }

    /// Every chat: its name, how its task stands and its rows.
    fn chats(app: &mut App) -> Vec<(String, TaskStatus, Vec<Row>)> {
        let chats = drawn_chats(app).iter();
        chats
            .map(|chat| (chat.name.clone(), chat.task_status(), rows_of(chat)))
            .collect()
    }

    fn texts(app: &mut App) -> Vec<String> {
        rows(app).into_iter().map(|row| row.text).collect()
    }

    fn bubbles(app: &mut App, text: &str) -> Vec<usize> {
        rows(app)
            .into_iter()
            .filter(|row| row.role == DisplayRole::User && row.text == text)
            .map(|row| row.images)
            .collect()
    }

    fn world(steps: impl IntoIterator<Item = Step>) -> World {
        World::start(ECHO_PLUGIN, ECHO_SOURCE, steps.into_iter().collect())
    }

    fn echo() -> Step {
        Step::new(call(ECHO_CALL, ECHO_TOOL, json!({})))
    }

    fn picture() -> ImageSource {
        ImageSource::new(ImageMediaType::Png, Arc::from(IMAGE_DATA))
    }

    /// The shim stands in for the host in every test that feeds the tab agent
    /// events alone, so both have to draw the same. The run holds a steered
    /// prompt and a call that writes a body, opens a subagent and moves to the
    /// background, where it ends after the run.
    #[test]
    fn one_trace_draws_alike_through_the_shim_and_the_host() {
        let (release, hold) = unbounded_channel();
        let (release_helper, hold_helper) = unbounded_channel();
        let steps = vec![
            echo().streaming(FIRST_ANSWER).held(hold),
            Step::new(call(HELPER_CALL, HELPER_TOOL, json!({}))),
            Step::new(answer(HELPER_ANSWER))
                .streaming(HELPER_ANSWER)
                .held(hold_helper),
            Step::new(answer(LAST_ANSWER)),
        ];
        let mut world = World::start(ECHO_PLUGIN, ECHO_SOURCE, steps);
        let mut hosted = world.handles.app();
        let mut shimmed = test_app();
        for app in [&mut hosted, &mut shimmed] {
            submit(app, FIRST_PROMPT, Vec::new());
        }
        let _ = world.next_request();
        for app in [&mut hosted, &mut shimmed] {
            submit(app, SECOND_PROMPT, vec![picture()]);
        }
        world.handles.until_heard();
        release.send(()).expect(GATE_CLOSED);
        // The call, then its subagent, which only asks once the call can move.
        for _ in 0..2 {
            let _ = world.next_request();
        }
        let plugins = world.host.event_handle();
        let moved = plugins.request_background_in(world.chat(), HELPER_CALL.to_owned());
        assert_eq!(wait_reply(moved, LONG_TIMEOUT), Some(MoveOutcome::Moved));
        let _ = world.next_request();
        release_helper.send(()).expect(GATE_CLOSED);
        let (drained, ended) = (Cell::new(false), Cell::new(false));
        let is_over = |update: &HostUpdate| {
            drained.set(drained.get() || is_drained(hosted.run_id)(update));
            let ends = |event: &SessionEvent| matches!(event, SessionEvent::ToolCall { call } if call.ended_at.is_some());
            ended.set(ended.get() || is_told(update, ends));
            drained.get() && ended.get()
        };
        let said = told_until(&mut world.handles, is_over);

        while let Ok(envelope) = try_recv(&mut world.handles.said) {
            shimmed.hear(envelope, |_| {});
        }
        let _ = shimmed.tick();
        let _ = take(&mut hosted, &world.handles, said);

        let drawn = chats(&mut hosted);
        assert_eq!(drawn, chats(&mut shimmed));
        let [main, helper] = &drawn[..] else {
            panic!("the session and the helper: {drawn:?}");
        };
        let texts: Vec<&str> = main.2.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(texts[..2], [FIRST_PROMPT, FIRST_ANSWER]);
        assert_eq!(texts[3], SECOND_PROMPT);
        assert_eq!(main.2[4].body.as_deref(), Some(HELPER_BODY));
        assert_eq!(helper.1, TaskStatus::Done);
        assert!(helper.2.iter().any(|row| row.text == HELPER_ANSWER));
        assert_eq!(hosted.status, Status::Idle);
        assert_eq!(hosted.spent(), shimmed.spent());
        let outputs = |app: &App| {
            let calls = app.told().root.calls.values();
            calls.filter(|it| it.call.output.is_some()).count()
        };
        assert_eq!(outputs(&hosted), outputs(&shimmed));
    }

    /// An output can be megabytes, so the folds of the host and the tab share
    /// one, and so does the row.
    #[test]
    fn an_output_is_shared_by_all_that_hold_it() {
        let mut world = world([echo(), Step::new(answer(FIRST_ANSWER))]);
        let mut app = world.handles.app();
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let said = told_until(&mut world.handles, is_drained(app.run_id));
        take(&mut app, &world.handles, said);

        let phone = Phone::attach(&world.handles);
        let id = ToolCallId(ECHO_CALL.into());
        let [of_host, of_tab] = [&phone.view, app.told()]
            .map(|view| view.root.calls[&id].call.output.as_ref().expect(NO_OUTPUT));
        assert!(Arc::ptr_eq(of_host, of_tab));

        let row = app.main_chat().tool_message(ECHO_CALL);
        let shown = row.and_then(|row| row.tool_output).expect(NO_OUTPUT);
        let of_tab = app.told().root.calls[&id].call.output.as_ref();
        assert!(Arc::ptr_eq(&shown, of_tab.expect(NO_OUTPUT)));
    }

    /// `/usage` asks it, and so does each reload.
    #[test]
    fn the_quota_of_a_tab_comes_from_its_host() {
        let mut world = world([Step::new(answer(FIRST_ANSWER))]);
        let mut app = world.handles.app();
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let said = told_until(&mut world.handles, is_drained(app.run_id));
        take(&mut app, &world.handles, said);

        let is_answer = |event: &SessionEvent| {
            let SessionEvent::Quota { providers } = event else {
                return false;
            };
            let mut states = providers.iter().map(|quota| &quota.state);
            states.all(|state| *state == QuotaState::Unsupported)
        };
        let command = ParsedCommand {
            name: "/usage".into(),
            args: String::new(),
            bang: false,
        };
        assert!(app.execute_command(command).is_empty());
        for _ in 0..2 {
            let said = told_until(&mut world.handles, |update| is_told(update, is_answer));
            take(&mut app, &world.handles, said);
            let asked = app.told().quota.iter().map(|quota| quota.provider.as_str());
            assert!(asked.eq([&*app.state.model.provider]));
            let reload = bound::REFRESH.to_key_event();
            assert!(app.update(Msg::Key(reload)).is_empty());
        }
    }

    /// The host may have told the start of the run by the Esc, or the tab has
    /// yet to read of it. Neither run nor bubble of the cut one comes back.
    #[test_case(false ; "before_the_tab_heard_it_start")]
    #[test_case(true ; "while_it_streams")]
    fn a_run_cut_by_esc_stays_quiet_on_the_hosts_stream(heard: bool) {
        let steps = [
            Step::stuck().streaming(FIRST_ANSWER),
            Step::new(answer(LAST_ANSWER)).streaming(LAST_ANSWER),
        ];
        let mut world = world(steps);
        let mut app = world.handles.app();
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let _ = world.next_request();
        if heard {
            let said = told_until(&mut world.handles, |update| {
                is_told(update, |event| {
                    matches!(event, SessionEvent::MessageChunk { .. })
                })
            });
            take(&mut app, &world.handles, said);
        }
        submit(&mut app, PROBE_TEXT, Vec::new());
        esc(&mut app, &world.handles);
        let left = texts(&mut app);
        assert!(!app.is_working());

        submit(&mut app, SECOND_PROMPT, Vec::new());
        let said = told_until(&mut world.handles, is_drained(app.run_id));
        take(&mut app, &world.handles, said);

        assert_eq!(left.contains(&FIRST_ANSWER.to_owned()), heard);
        let drawn = texts(&mut app);
        assert_eq!(drawn[..left.len()], left);
        assert_eq!(drawn[left.len()..], [SECOND_PROMPT, LAST_ANSWER]);
        assert_eq!(app.status, Status::Idle);
    }

    /// Picks the `n`th end of a run of the session.
    fn is_nth_end(n: usize) -> impl Fn(&HostUpdate) -> bool {
        let ends = Cell::new(0);
        move |update| {
            let ended = is_told(update, |event| {
                matches!(event, SessionEvent::RunEnded { .. })
            });
            ends.set(ends.get() + usize::from(ended));
            ended && ends.get() == n
        }
    }

    fn queue_behind(_world: &World, app: &mut App) {
        // Another mode shares no run, so the prompt gets one of its own.
        app.set_mode(Mode::Plan);
        submit(app, SECOND_PROMPT, vec![picture()]);
        app.set_mode(Mode::Build);
    }

    fn steer(_world: &World, app: &mut App) {
        submit(app, SECOND_PROMPT, vec![picture()]);
    }

    fn send_from_a_phone(world: &World, _app: &mut App) {
        Phone::attach(&world.handles).prompt();
    }

    /// Another client of the tab's session.
    struct Phone<'a> {
        host: &'a LocalHost,
        subscription: SubscriptionId,
        /// The host's fold, as it told it on the attach.
        view: SessionView,
    }

    impl<'a> Phone<'a> {
        /// The host has all the tab sent by then.
        fn attach(handles: &'a Hosted) -> Self {
            handles.until_heard();
            let host = &*handles.host;
            let request = phone_request(&handles.id(), None);
            runtime().block_on(async {
                let mut subscription = host.subscribe(request).await.expect(PHONE);
                let mut view = SessionView::default();
                while let Some(told) = subscription.events.next().await {
                    if matches!(told.event, SessionEvent::ReplayComplete) {
                        break;
                    }
                    view.apply(&told);
                }
                Self {
                    host,
                    subscription: subscription.id,
                    view,
                }
            })
        }

        fn prompt(&self) {
            self.send(Command::Prompt {
                input: PromptInput {
                    text: SECOND_PROMPT.into(),
                    images: vec![Image::from(&picture())],
                },
            });
        }

        fn send(&self, command: Command) {
            let sent = self.host.send(&self.subscription, mint_key(), command);
            runtime().block_on(sent).expect(PHONE);
        }
    }

    /// Whichever way a prompt reaches a run, its bubble is drawn once, with its
    /// image. It joins the run in flight or gets one of its own.
    #[test_case(queue_behind, false ; "queued")]
    #[test_case(steer, true ; "steered")]
    #[test_case(send_from_a_phone, false ; "from_another_client")]
    fn a_prompt_gets_one_bubble(send: fn(&World, &mut App), joins: bool) {
        let (release, hold) = unbounded_channel();
        let steps = [
            Step::new(answer(FIRST_ANSWER)).held(hold),
            Step::new(answer(LAST_ANSWER)).streaming(LAST_ANSWER),
        ];
        let mut world = world(steps);
        let mut app = world.handles.app();
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let _ = world.next_request();

        send(&world, &mut app);
        world.handles.until_heard();
        release.send(()).expect(GATE_CLOSED);
        let runs = if joins { 1 } else { 2 };
        let said = told_until(&mut world.handles, is_nth_end(runs));
        let steers = said.iter().filter(|update| {
            is_told(update, |event| {
                matches!(event, SessionEvent::Steered { item: Some(_), .. })
            })
        });
        assert_eq!(steers.count(), usize::from(joins));
        let _ = take(&mut app, &world.handles, said);

        assert_eq!(bubbles(&mut app, FIRST_PROMPT), [0]);
        assert_eq!(bubbles(&mut app, SECOND_PROMPT), [1]);
        assert_eq!(app.main_chat().last_message_text(), LAST_ANSWER);
        assert_eq!(app.status, Status::Idle);
        assert!(!app.is_working());
    }

    /// Hears the host up to the update `is_last` picks. The tab has to read as
    /// busy all along, and as in a turn for as long as the host has a run open.
    fn stay_busy_until(app: &mut App, handles: &mut Hosted, is_last: impl Fn(&HostUpdate) -> bool) {
        let mut in_run = false;
        for update in told_until(handles, is_last) {
            let starts = |event: &SessionEvent| matches!(event, SessionEvent::RunStarted { .. });
            let ends = |event: &SessionEvent| matches!(event, SessionEvent::RunEnded { .. });
            in_run = is_told(&update, starts) || (in_run && !is_told(&update, ends));
            assert!(app.is_working(), "{READS_IDLE}");
            let _ = take(app, handles, vec![update]);
            assert!(!in_run || app.status == Status::Streaming, "{READS_IDLE}");
        }
    }

    fn type_next(_world: &World, app: &mut App) {
        submit(app, SECOND_PROMPT, Vec::new());
    }

    /// The host says so ahead of the end of the compaction.
    fn wake(world: &World, _app: &mut App) {
        SessionMailbox::notify(world.chat(), PROBE_TEXT.into(), None, true).unwrap();
    }

    /// The compaction runs under the id of the run it was queued in, whose end
    /// left the tab idle. What comes next must neither hide it nor be hidden.
    #[test_case(type_next ; "then_a_prompt")]
    #[test_case(wake ; "then_a_wake")]
    fn a_compaction_queued_mid_run_keeps_the_tab_busy(next: fn(&World, &mut App)) {
        let (release, hold) = unbounded_channel();
        let (release_summary, hold_summary) = unbounded_channel();
        let steps = [
            Step::new(answer(FIRST_ANSWER)).held(hold),
            Step::new(answer(LAST_ANSWER)).held(hold_summary),
            Step::new(answer(PROBE_TEXT)).streaming(PROBE_TEXT),
        ];
        let mut world = world(steps);
        let mut app = world.handles.app();
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let _ = world.next_request();
        app.queue_compact(None);
        release.send(()).expect(GATE_CLOSED);
        stay_busy_until(&mut app, &mut world.handles, |update| {
            is_told(update, |event| {
                let compacts = |cause: &RunCause| matches!(cause, RunCause::Compact { .. });
                matches!(event, SessionEvent::RunStarted { cause, .. } if compacts(cause))
            })
        });
        assert_eq!(app.status, Status::Streaming, "{READS_IDLE}");

        next(&world, &mut app);
        release_summary.send(()).expect(GATE_CLOSED);
        stay_busy_until(&mut app, &mut world.handles, is_nth_end(1));
        assert!(app.is_working(), "{READS_IDLE}");
        stay_busy_until(&mut app, &mut world.handles, is_nth_end(1));

        app.main_chat().flush();
        assert_eq!(app.main_chat().last_message_text(), PROBE_TEXT);
        assert!(!app.is_working());
    }

    /// The user types before the tab heard of the other client's run, whose end
    /// comes as theirs starts.
    #[test]
    fn a_run_behind_another_clients_keeps_the_tab_busy() {
        let (release, hold) = unbounded_channel();
        let steps = [
            Step::new(answer(FIRST_ANSWER)).held(hold),
            Step::new(answer(LAST_ANSWER)).streaming(LAST_ANSWER),
        ];
        let mut world = world(steps);
        let mut app = world.handles.app();
        Phone::attach(&world.handles).prompt();
        let _ = world.next_request();
        submit(&mut app, FIRST_PROMPT, Vec::new());
        release.send(()).expect(GATE_CLOSED);

        stay_busy_until(&mut app, &mut world.handles, is_nth_end(2));

        assert_eq!(app.main_chat().last_message_text(), LAST_ANSWER);
        assert!(!app.is_working());
    }

    /// Another client's prompt shows with its picture as its run starts, which can
    /// be long before its message. Esc stops that run, and it still shows, cut.
    #[test_case(false ; "from_idle")]
    #[test_case(true ; "with_a_prompt_typed_behind")]
    fn esc_stops_another_clients_prompt_as_its_run_starts(typed: bool) {
        let mut world = world([Step::stuck()]);
        let mut app = world.handles.app();
        Phone::attach(&world.handles).prompt();
        let started = told_until(&mut world.handles, |update| {
            is_told(update, |event| {
                matches!(event, SessionEvent::RunStarted { .. })
            })
        });
        let _ = take(&mut app, &world.handles, started);
        assert!(app.is_working());
        assert_eq!(bubbles(&mut app, SECOND_PROMPT), [1]);
        if typed {
            submit(&mut app, FIRST_PROMPT, Vec::new());
        }

        esc(&mut app, &world.handles);
        assert!(!app.is_working());
        let said = told_until(&mut world.handles, is_nth_end(1));
        let _ = take(&mut app, &world.handles, said);

        assert_eq!(bubbles(&mut app, SECOND_PROMPT), [1]);
        assert_eq!(app.status, Status::Idle);
        assert!(!app.is_working());
    }

    /// Nothing the tab sent ran, and the user still hears that it is done.
    #[test]
    fn another_clients_run_drains_too() {
        let mut world = world([Step::new(answer(LAST_ANSWER))]);
        let mut app = world.handles.app();
        app.exit_when_done(None);
        Phone::attach(&world.handles).prompt();

        let said = told_until(&mut world.handles, |update| {
            matches!(update, HostUpdate::Drained { run_id: None })
        });
        let mut notifications = take(&mut app, &world.handles, said);

        assert!(!notifications.waiting_for_drain());
        assert_eq!(app.exit_request, ExitRequest::Success);
        let response = Some(LAST_ANSWER.to_owned());
        assert_eq!(
            notifications.reconcile(&SessionStatus::of(&app)),
            Some(Notification::TurnComplete { response })
        );
    }

    /// When the user typed the prompt that is not to be cut. The one ahead of
    /// the rewind is typed in plan mode, which it keeps.
    #[derive(Clone, Copy, PartialEq)]
    enum Typed {
        WhileIdle,
        MidRun,
        MidRunAheadOfTheRewind,
    }

    /// The user goes on while the host still cuts, also when it has a run to
    /// stop first. The cut takes that run, and what was queued runs after it.
    #[test_case(Typed::WhileIdle ; "idle")]
    #[test_case(Typed::MidRun ; "mid_run")]
    #[test_case(Typed::MidRunAheadOfTheRewind ; "ahead_of_it")]
    fn a_rewind_leaves_the_prompts_that_wait(typed: Typed) {
        let mid_run = typed != Typed::WhileIdle;
        let second = if mid_run {
            Step::stuck().streaming(PROBE_TEXT)
        } else {
            Step::new(answer(PROBE_TEXT)).streaming(PROBE_TEXT)
        };
        let steps = [
            Step::new(answer(FIRST_ANSWER)).streaming(FIRST_ANSWER),
            second,
            Step::new(answer(LAST_ANSWER)).streaming(LAST_ANSWER),
        ];
        let mut world = world(steps);
        let mut app = world.handles.app();
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let said = told_until(&mut world.handles, is_drained(app.run_id));
        let _ = take(&mut app, &world.handles, said);
        submit(&mut app, SECOND_PROMPT, Vec::new());
        let run_id = app.run_id;
        let said = told_until(&mut world.handles, |update| {
            let streams = |event: &SessionEvent| matches!(event, SessionEvent::MessageChunk { .. });
            is_drained(run_id)(update) || (mid_run && is_told(update, streams))
        });
        let _ = take(&mut app, &world.handles, said);

        if typed == Typed::MidRunAheadOfTheRewind {
            app.set_mode(Mode::Plan);
            submit(&mut app, RESTORED_TEXT, vec![picture()]);
            app.set_mode(Mode::Build);
        }
        let to = ask_to_rewind(&mut app);
        app.send_rewind(to);
        if typed != Typed::MidRunAheadOfTheRewind {
            submit(&mut app, RESTORED_TEXT, vec![picture()]);
        }
        let said = told_until(&mut world.handles, is_drained(app.queue_run()));
        let told = said.iter();
        for mode in told.filter_map(|update| queued_mode(update, RESTORED_TEXT)) {
            let is_plan = matches!(mode, SessionMode::Plan { .. });
            assert_eq!(is_plan, typed == Typed::MidRunAheadOfTheRewind);
        }
        let _ = take(&mut app, &world.handles, said);

        assert_eq!(bubbles(&mut app, RESTORED_TEXT), [1]);
        let expected = [FIRST_PROMPT, FIRST_ANSWER, RESTORED_TEXT, LAST_ANSWER];
        assert_eq!(texts(&mut app), expected);
        assert_eq!(app.input_box.buffer.value(), SECOND_PROMPT);
        assert_eq!(app.status, Status::Idle);
        assert!(!app.is_working());
    }

    /// The mode the prompt `text` waits under, when `update` lists it.
    fn queued_mode<'a>(update: &'a HostUpdate, text: &str) -> Option<&'a SessionMode> {
        let HostUpdate::Session(told) = update else {
            return None;
        };
        let SessionEvent::Queue { items } = &told.event.event else {
            return None;
        };
        items.iter().find_map(|item| match &item.work {
            QueuedWork::Prompt { input, mode, .. } if input.text == text => Some(mode),
            _ => None,
        })
    }

    /// Picks the second prompt in the rewind picker. Returns where the host is
    /// to cut.
    fn ask_to_rewind(app: &mut App) -> Cursor {
        let entry = RewindEntry {
            turn_index: 2,
            prompt_preview: String::new(),
            prompt_text: SECOND_PROMPT.into(),
        };
        match <[Action; 1]>::try_from(app.rewind_to(entry)) {
            Ok([Action::Rewind(to)]) => to,
            _ => panic!("{NOT_ASKED_TO_CUT}"),
        }
    }

    /// The host refuses to cut, so the run goes on and reads what was typed
    /// behind the rewind. Its end is still the one the tab waits for.
    #[test]
    fn a_run_that_reads_a_prompt_behind_a_refused_rewind_drains() {
        let (release, hold) = unbounded_channel();
        let steps = [
            Step::new(answer(FIRST_ANSWER)),
            Step::new(answer(PROBE_TEXT)).held(hold),
            Step::new(answer(LAST_ANSWER)).streaming(LAST_ANSWER),
        ];
        let mut world = world(steps);
        let mut app = world.handles.app();
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let said = told_until(&mut world.handles, is_drained(app.run_id));
        let _ = take(&mut app, &world.handles, said);
        submit(&mut app, SECOND_PROMPT, Vec::new());
        for _ in 0..2 {
            let _ = world.next_request();
        }
        let is_second = |event: &SessionEvent| match event {
            SessionEvent::MessageCommitted(told) => told.message.user_text() == Some(SECOND_PROMPT),
            _ => false,
        };
        let said = told_until(&mut world.handles, |update| is_told(update, is_second));
        let _ = take(&mut app, &world.handles, said);

        let to = ask_to_rewind(&mut app);
        app.send_rewind(Cursor {
            message: MessageId(LOST_ID.into()),
            ..to
        });
        submit(&mut app, RESTORED_TEXT, Vec::new());
        let said = told_until(&mut world.handles, |update| {
            queued_mode(update, RESTORED_TEXT).is_some()
        });
        let _ = take(&mut app, &world.handles, said);
        world.handles.until_heard();
        release.send(()).expect(GATE_CLOSED);
        let said = told_until(&mut world.handles, is_drained(app.queue_run()));
        let notifications = take(&mut app, &world.handles, said);

        assert_eq!(bubbles(&mut app, RESTORED_TEXT), [0]);
        assert_eq!(app.main_chat().last_message_text(), LAST_ANSWER);
        assert!(!notifications.waiting_for_drain());
        assert!(!app.is_working());
    }

    /// The host numbers the runs of other clients on from the tab's, and an Esc
    /// covers them all, but not what the tab sends next.
    #[test]
    fn a_prompt_runs_after_esc_cut_another_clients_run() {
        let steps = [
            Step::new(answer(FIRST_ANSWER)),
            Step::stuck().streaming(PROBE_TEXT),
            Step::new(answer(LAST_ANSWER)).streaming(LAST_ANSWER),
        ];
        let mut world = world(steps);
        let mut app = world.handles.app();
        Phone::attach(&world.handles).prompt();
        let said = told_until(&mut world.handles, is_nth_end(1));
        let _ = take(&mut app, &world.handles, said);
        Phone::attach(&world.handles).prompt();
        let said = told_until(&mut world.handles, |update| {
            is_told(update, |event| {
                matches!(event, SessionEvent::MessageChunk { .. })
            })
        });
        let _ = take(&mut app, &world.handles, said);

        esc(&mut app, &world.handles);
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let said = told_until(&mut world.handles, is_drained(app.run_id));
        let _ = take(&mut app, &world.handles, said);

        assert_eq!(app.main_chat().last_message_text(), LAST_ANSWER);
    }

    /// The tab falls behind on every event, so the fold is all it gets and
    /// nothing in there says what became of the prompt.
    #[test]
    fn a_prompt_dropped_unheard_holds_nothing_up() {
        let _runtime = enter_runtime();
        let (mut handles, reported, _release) = gated(without_a_feed());
        let mut app = handles.app();
        submit(&mut app, FIRST_PROMPT, Vec::new());
        reported.recv_timeout(LONG_TIMEOUT).expect(NO_CALL);
        app.set_mode(Mode::Plan);
        submit(&mut app, SECOND_PROMPT, Vec::new());
        app.set_mode(Mode::Build);

        Phone::attach(&handles).send(Command::Cancel {
            target: CancelTarget::All,
        });
        let said = told_until(&mut handles, is_drained(app.run_id));
        let _ = take(&mut app, &handles, said);

        assert_eq!(app.status, Status::Idle);
        assert!(!app.is_working());
    }

    /// A world whose plugin flashes all it hears of the session.
    fn listened_to(steps: impl IntoIterator<Item = Step>) -> World {
        let source = format!("{ECHO_SOURCE}{LISTENER_SOURCE}");
        World::start(ECHO_PLUGIN, &source, steps.into_iter().collect())
    }

    /// What plugins heard until `last`, each checked to be of the session `id`.
    fn heard_until(world: &mut World, id: MakiId, last: &str) -> Vec<String> {
        let id = id.to_string();
        let mut heard = Vec::new();
        while heard.last().is_none_or(|event| event != last) {
            let action = wait_next(&mut world.ui, LONG_TIMEOUT).expect(NOT_HEARD);
            let UiAction::FlashFor { text: flash, .. } = action else {
                continue;
            };
            let (session, event) = flash.split_once(' ').expect(NOT_HEARD);
            assert_eq!(session, id);
            heard.push(event.to_owned());
        }
        heard
    }

    /// Plugins hear of two turns queued up in the order they went, however far
    /// behind the agent the screen is.
    #[test]
    fn plugins_hear_the_turns_in_order() {
        let (release, hold) = unbounded_channel();
        let steps = [
            echo().held(hold),
            Step::new(answer(FIRST_ANSWER)),
            Step::new(answer(LAST_ANSWER)),
        ];
        let mut world = listened_to(steps);
        let mut app = world.handles.app();
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let _ = world.next_request();
        queue_behind(&world, &mut app);
        release.send(()).expect(GATE_CLOSED);
        let _ = told_until(&mut world.handles, is_nth_end(2));
        world
            .host
            .event_handle()
            .fire(Some(&world.chat()), HostEvent::SessionReset {});

        let id = world.chat();
        let heard = heard_until(&mut world, id, "SessionReset");
        let expected = [
            "TurnStart first-turn",
            "TurnComplete",
            "ToolStart toolu_echo echo_probe",
            "ToolDone toolu_echo echo_probe",
            "TurnComplete",
            "TurnEnd finished",
            "TurnStart second-turn",
            "TurnComplete",
            "TurnEnd finished",
            "SessionReset",
        ];
        assert_eq!(heard, expected);
    }

    /// As on every other host: whoever saw a call start sees it end.
    #[test]
    fn plugins_hear_the_end_of_a_call_esc_cut() {
        let mut world = listened_to([Step::new(call(STUCK_CALL, STUCK_TOOL, json!({})))]);
        let mut app = world.handles.app();
        let id = world.chat();
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let started = format!("ToolStart {STUCK_CALL} {STUCK_TOOL}");
        let _ = heard_until(&mut world, id, &started);

        esc(&mut app, &world.handles);
        let cancelled = "TurnEnd cancelled";
        let heard = heard_until(&mut world, id, cancelled);
        assert_eq!(
            heard,
            [
                &format!("ToolDone {STUCK_CALL} {STUCK_TOOL} is_error"),
                cancelled
            ]
        );
    }

    /// The user answers the ask of the one guarded call the model makes, with `keys`. Without
    /// any, nothing may ask him. Returns once the queue drained.
    fn run_guarded(app: &mut App, handles: &mut Hosted, keys: &[char]) {
        let asks = |update: &HostUpdate| matches!(update, HostUpdate::Ask { .. });
        submit(app, FIRST_PROMPT, Vec::new());
        if !keys.is_empty() {
            let said = told_until(handles, asks);
            take(app, handles, said);
        }
        for typed in keys {
            for action in app.update(Msg::Key(key(KeyCode::Char(*typed)))) {
                let Action::AnswerAsk { ask, answer } = action else {
                    panic!("{NOT_ANSWERED}");
                };
                handles.tab.queue.answer(ask, answer);
            }
        }
        let is_over = is_drained(app.run_id);
        let said = told_until(handles, |update| asks(update) || is_over(update));
        assert!(!said.iter().any(asks), "{OWN_RULES}");
        take(app, handles, said);
    }

    /// The user allows a tool for one session. Another one of the same host asks him all the
    /// same, and so do both files say.
    #[test]
    fn each_session_has_rules_of_its_own() {
        let steps = (0..3).flat_map(|nth| {
            let input = json!({ "target": GUARDED_TOOL });
            let guarded = call(&format!("{GUARDED_CALL}{nth}"), GUARDED_TOOL, input);
            [guarded, answer(LAST_ANSWER)].map(Step::new)
        });
        let mut world = World::start(GUARDED_TOOL, GUARDED_SOURCE, steps.collect());
        let mut beside = world.handles.beside(new_session(None, CWD.into()));
        let (mut app, mut other) = (world.handles.app(), beside.app());

        run_guarded(&mut app, &mut world.handles, &['s', 'y']);
        run_guarded(&mut other, &mut beside, &['y']);
        run_guarded(&mut app, &mut world.handles, &[]);

        let allowed = &[StoredEffect::Allow][..];
        for (handles, rules) in [(&world.handles, allowed), (&beside, &[][..])] {
            let stored = handles.shut_down();
            let stored = stored.meta.session_rules.iter().map(|rule| rule.effect);
            assert_eq!(stored.collect::<Vec<_>>(), rules, "{OWN_RULES}");
        }
    }

    fn type_line(app: &mut App, line: &str) -> Vec<Action> {
        for typed in line.chars() {
            app.update(Msg::Key(key(KeyCode::Char(typed))));
        }
        app.update(Msg::Key(key(KeyCode::Enter)))
    }

    /// All the tab keeps reaches its host, and what another client sets of it since
    /// stays as that client said, or two tabs on one session would go on for good.
    #[test]
    fn a_tab_tells_what_it_keeps_and_answers_nobody() {
        let _runtime = enter_runtime();
        let mut handles = stub();
        let mut app = handles.app();
        let elsewhere = TempDir::new().unwrap();
        let folder = elsewhere.path().canonicalize().unwrap();
        app.set_mode(Mode::Plan);
        app.set_title(NAMED.into());
        type_line(&mut app, &format!("/cd {}", folder.display()));
        app.update(Msg::Paste(DRAFT.into()));
        app.sync_host();

        let mut phone = Phone::attach(&handles);
        assert_eq!(phone.view.draft, DRAFT);
        assert_eq!(phone.view.title.as_deref(), Some(NAMED));
        assert_eq!(phone.view.cwd.as_ref(), Some(&folder));
        let plan = phone.view.plan_file.clone().expect(DRAFT);
        assert_eq!(app.state.plan.path(), Some(plan.path.as_path()));

        app.set_mode(Mode::Build);
        app.sync_host();
        let said = Command::SetDraft {
            text: PHONE_DRAFT.into(),
            writers: None,
        };
        phone.send(said);
        phone.send(Command::SetTitle {
            title: PHONE_TITLE.into(),
        });
        phone.send(Command::SetCwd {
            cwd: env::temp_dir(),
        });
        phone.send(Command::Config {
            change: ConfigChange::Mode {
                mode: SessionMode::Plan {
                    path: Some(plan.path.clone()),
                },
            },
        });
        phone.send(Command::SetPlanFile {
            path: Some(plan.path),
            shown: true,
        });
        let last =
            |event: &SessionEvent| matches!(event, SessionEvent::PlanFile { shown, .. } if *shown);
        let said = told_until(&mut handles, |update| is_told(update, last));
        take(&mut app, &handles, said);
        phone = Phone::attach(&handles);
        for _ in 0..2 {
            app.sync_host_now();
        }
        let after = Phone::attach(&handles);
        assert_eq!(after.view.draft, PHONE_DRAFT, "{ANSWERS_BACK}");
        assert_eq!(after.view.title, phone.view.title, "{ANSWERS_BACK}");
        assert_eq!(after.view.cwd, phone.view.cwd, "{ANSWERS_BACK}");
        assert_eq!(after.view.plan_file, phone.view.plan_file, "{ANSWERS_BACK}");
        assert!(after.view.plan_file.is_some_and(|plan| plan.shown));

        app.update(Msg::Key(key(KeyCode::Char(ALLOW_ONCE_KEY))));
        app.sync_host_now();
        let typed = format!("{DRAFT}{ALLOW_ONCE_KEY}");
        assert_eq!(Phone::attach(&handles).view.draft, typed);

        // As the user implements the plan. The host refuses to drop the file while
        // it is in plan mode.
        app.set_mode(Mode::Build);
        app.state.plan = PlanState::None;
        app.sync_host();
        assert_eq!(Phone::attach(&handles).view.plan_file, None);
    }

    /// The process is in the folder by then, so all the user gets is why the session
    /// does not say so.
    #[test]
    fn a_folder_the_host_refuses_is_told() {
        let _runtime = enter_runtime();
        let mut handles = stub();
        let mut app = handles.app();
        let gone = TempDir::new().unwrap().path().join(LOST_ID);
        app.queue.set_cwd(gone);
        let refused = |update: &HostUpdate| matches!(update, HostUpdate::Refused { .. });
        let said = told_until(&mut handles, refused);
        take(&mut app, &handles, said);
        assert!(app.flash_text().is_some());
    }

    /// The host has the inbox of a session a plugin opened beside the chat like that of
    /// any subagent. The tab hears of it from the host's stream alone, takes a message for
    /// it to the host, and shows what waits there.
    #[test]
    fn a_message_for_a_plugins_own_session_goes_through_its_host() {
        let _runtime = enter_runtime();
        let mut handles = stub();
        let mut app = handles.app();
        let control = Arc::new(SessionControl::default());
        let info = SubagentInfo {
            control: Arc::clone(&control),
            ..subagent_info(HELPER_CALL, RESEARCH_NAME)
        };
        let envelope = Envelope {
            event: AgentEvent::TextDelta {
                text: HELPER_ANSWER.into(),
            },
            subagent: Some(info),
            run_id: app.run_id,
        };
        handles.stream().send_envelope(envelope).unwrap();
        let opened = |event: &SessionEvent| matches!(event, SessionEvent::Subagent { .. });
        let said = told_until(&mut handles, |update| is_told(update, opened));
        take(&mut app, &handles, said);

        app.focus_task(HELPER_CALL).unwrap();
        type_line(&mut app, SECOND_PROMPT);

        // A timeout needs the runtime as it is made.
        let arrived = async { timeout(LONG_TIMEOUT, control.wait_nonempty()).await };
        runtime().block_on(arrived).expect(NEVER_REACHED_IT);
        let told = |event: &SessionEvent| matches!(event, SessionEvent::Inbox { .. });
        let said = told_until(&mut handles, |update| is_told(update, told));
        take(&mut app, &handles, said);
        let waiting = control.waiting();
        let shown = app.chats[1].unread();
        let shown: Vec<_> = shown.map(|it| (it.id.0.clone(), it.text.clone())).collect();
        assert_eq!(waiting.len(), 1);
        assert_eq!(shown, waiting);
    }

    /// A build before message ids and stored owners wrote it. The names an open
    /// gives, or the result it drops that no call asked for, are no compaction,
    /// and there is no archive to get the tasks beside the chat back from.
    #[test_case(false ; "named")]
    #[test_case(true ; "named_and_repaired")]
    fn an_old_session_keeps_the_work_beside_it_as_it_opens(repaired: bool) {
        let _runtime = enter_runtime();
        let handles = stub();
        let mut old = AppSession::new(KNOWN_MODEL, CWD);
        if repaired {
            let orphan = ContentBlock::tool_result(ECHO_CALL, FIRST_ANSWER, false);
            old.push_message(Message {
                content: vec![orphan],
                ..Default::default()
            });
        }
        old.push_message(Message::user(RESUMED_HISTORY_TEXT.into()));
        old.push_message(answer(FIRST_ANSWER).message);
        store_work_beside(&mut old);
        let id = old.id;
        let stored = StoredTab::claimed(old, &handles.storage());
        stored.claim.persist(&stored.session).unwrap();
        drop(stored);

        let opened = handles.beside(resume(id));
        let mut app = opened.app();
        app.set_title(NAMED.into());
        app.sync_host();

        let session = opened.shut_down();
        assert_eq!(session.title, NAMED);
        assert_eq!(session.messages().len(), 2);
        assert!(session.messages().iter().all(|m| m.message_id.is_some()));
        assert_eq!(whole_tasks(&session), WORK_BESIDE);
    }

    /// The host holds no event back and keeps none, so each one costs the tab
    /// its stream and it takes the fold instead. What the user typed never
    /// leaves the screen meanwhile.
    #[test]
    fn a_tab_that_missed_the_log_draws_from_the_fold() {
        let _runtime = enter_runtime();
        let provider = Replies::of(&[FIRST_ANSWER, LAST_ANSWER]);
        let mut handles = hosted(provider, without_a_feed());
        let mut app = handles.app();

        let mut resyncs = 0;
        let mut notifications = RunNotificationState::default();
        for prompt in [FIRST_PROMPT, SECOND_PROMPT] {
            submit(&mut app, prompt, vec![picture()]);
            let said = told_until(&mut handles, is_drained(app.run_id));
            for update in said {
                resyncs +=
                    usize::from(matches!(&update, HostUpdate::Resync(resync) if !resync.attached));
                let _ = follow_host(&mut app, &handles.tab.queue, &mut notifications, update);
                assert_eq!(bubbles(&mut app, prompt), [1]);
            }
            assert_eq!(app.status, Status::Idle);
            assert!(!app.is_working());
        }

        assert!(resyncs > 0, "{NEVER_FELL_BEHIND}");
        app.main_chat().flush();
        let expected = [FIRST_PROMPT, FIRST_ANSWER, SECOND_PROMPT, LAST_ANSWER];
        assert_eq!(texts(&mut app), expected);
        assert_eq!(app.spent().input, 2 * Replies::INPUT);
    }

    /// The tab shows what is left. It takes back no prompt it did not ask to
    /// rewind to, and its queue stays.
    #[test]
    fn another_clients_rewind_redraws_what_is_left() {
        let steps = [
            Step::new(answer(FIRST_ANSWER)).streaming(FIRST_ANSWER),
            Step::new(answer(LAST_ANSWER)).streaming(LAST_ANSWER),
            Step::new(answer(PROBE_TEXT)).streaming(PROBE_TEXT),
        ];
        let mut world = world(steps);
        let mut app = world.handles.app();
        for prompt in [FIRST_PROMPT, SECOND_PROMPT] {
            submit(&mut app, prompt, Vec::new());
            let said = told_until(&mut world.handles, is_drained(app.run_id));
            take(&mut app, &world.handles, said);
        }
        let phone = Phone::attach(&world.handles);
        let transcript = &phone.view.root.transcript;
        let second = transcript[transcript.len() - 2].id.clone();
        phone.send(Command::Rewind {
            to: Cursor {
                message: second,
                side: CursorSide::Before,
            },
        });
        let said = told_until(&mut world.handles, |update| {
            matches!(update, HostUpdate::CutElsewhere)
        });
        take(&mut app, &world.handles, said);
        assert_eq!(texts(&mut app), [FIRST_PROMPT, FIRST_ANSWER]);
        assert!(app.input_box.is_empty());

        submit(&mut app, RESTORED_TEXT, Vec::new());
        let said = told_until(&mut world.handles, is_drained(app.run_id));
        take(&mut app, &world.handles, said);
        let expected = [FIRST_PROMPT, FIRST_ANSWER, RESTORED_TEXT, PROBE_TEXT];
        assert_eq!(texts(&mut app), expected);
    }

    fn is_login(update: &HostUpdate) -> bool {
        is_told(update, |event| {
            matches!(
                event,
                SessionEvent::Ask {
                    ask: Ask::Auth { .. },
                    ..
                }
            )
        })
    }

    /// Enter, as the event loop does it.
    fn press_enter(app: &mut App, handles: &Hosted) {
        for action in app.update(Msg::Key(key(KeyCode::Enter))) {
            let Action::AnswerForm { ask, answer } = action else {
                panic!("{NOT_ANSWERED}");
            };
            handles.tab.queue.answer_form(ask, answer);
        }
    }

    /// The run of the session waits on a login, and so does the subagent of a call it
    /// moved. The rows go below all that was said before, and one Enter is for both.
    #[test]
    fn one_enter_retries_every_parked_run() {
        let _runtime = enter_runtime();
        let provider = Replies {
            lapsed: AtomicBool::new(true),
            ..Replies::of(&[LAST_ANSWER])
        };
        let mut handles = hosted(provider, HostSettings::default());
        let mut app = handles.app();
        submit(&mut app, FIRST_PROMPT, Vec::new());

        let said = told_until(&mut handles, is_login);
        take(&mut app, &handles, said);
        assert_eq!(texts(&mut app), [FIRST_PROMPT, AUTH_EXPIRED_MSG]);
        assert!(app.awaiting_input());

        let (answer_tx, mut answers) = unbounded_channel();
        let asker = SubagentInfo {
            answer_tx: Some(answer_tx),
            ..subagent_info(MOVED_ID, RESEARCH_NAME)
        };
        for (event, subagent) in [
            (tool_start(MOVED_ID, SLOW_TOOL), None),
            (moved_done(MOVED_ID), None),
            (AgentEvent::AuthRequired, Some(asker)),
        ] {
            let envelope = Envelope {
                event,
                subagent,
                run_id: app.run_id,
            };
            handles.stream().send_envelope(envelope).unwrap();
        }
        let said = told_until(&mut handles, is_login);
        take(&mut app, &handles, said);
        let tab = app.chats.last().unwrap();
        assert_eq!(tab.last_message_text(), AUTH_EXPIRED_MSG);

        press_enter(&mut app, &handles);
        assert!(!app.awaiting_input());
        let answer = wait_next(&mut answers, LONG_TIMEOUT);
        assert_eq!(answer.as_deref(), Some(LOGIN_RETRY), "{NOT_ANSWERED}");
        let said = told_until(&mut handles, is_drained(app.run_id));
        take(&mut app, &handles, said);
        assert_eq!(texts(&mut app).last().unwrap(), LAST_ANSWER);
        assert!(!app.awaiting_input());
    }

    /// A monitor can prompt before the user sends anything, so the seed has to know whether
    /// the chat plans from the moment the session exists.
    #[test]
    fn a_new_session_plans_from_the_start() {
        let _runtime = enter_runtime();
        let mut request = new_session(None, CWD.into());
        if let OpenSession::New { config, .. } = &mut request {
            config.mode = Some(SessionMode::Plan { path: None });
        }
        let planning = stub().beside(request);
        assert_eq!(
            AgentSeed::background_write_block(planning.tab.session()).as_deref(),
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
