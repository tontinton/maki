mod host;
#[cfg(test)]
mod model;
mod port;
mod remote;
mod settings;
pub(crate) mod shared_queue;
#[cfg(test)]
mod spoken;

use std::env;
use std::mem;
use std::panic::resume_unwind;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use futures::FutureExt;
use futures::future::maybe_done;
use maki_agent::agent::publish_live_history;
use maki_agent::channel::try_recv;
use maki_agent::headless::Connector;
use maki_agent::permissions::PermissionManager;
use maki_agent::{
    CancelToken, CancelTrigger, Envelope, EventSender, HistorySnapshot, SessionMailbox,
    SharedMessages,
};
#[cfg(test)]
use maki_agent::{McpConfigErrors, McpSnapshotReader};
use maki_lua::EventHandle;
use maki_protocol::{AskKinds, ClientInfo, ClientKind, ConfigChange, SessionConfig, Subscriber};
use maki_providers::Model;
use maki_server::persist::Recorder;
use maki_server::{AttachRequest, Attached, AttachingHost, PluginFeed};
use maki_storage::id::MakiId;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_util::task::AbortOnDropHandle;
use tracing::{info, warn};

use crate::app::{App, RESTORE_RUNS_FROM};
use crate::{AppSession, Claimed};

use self::host::TabHost;
pub(crate) use self::host::{HostUpdate, Resync, Told};
pub(crate) use self::remote::{Left, RemoteTab, Unanswered};
use self::settings::Said;
pub(crate) use self::settings::{DRAFT_GAP, Kept, apply_change};
pub(crate) use self::shared_queue::{QueuedMessage, TabQueue};
#[cfg(test)]
use self::spoken::Spoken;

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

/// What a tab starts its session on: the session, the right to write it and the
/// settings the tab shows. The host takes all of it over from there.
pub(crate) struct TabStart {
    /// As the tab opened it.
    pub(crate) session: Arc<AppSession>,
    pub(crate) claimed: Claimed,
    /// As the catalog has it, before the session's cap.
    pub(crate) model: Model,
    pub(crate) config: SessionConfig,
    pub(crate) permissions: Arc<PermissionManager>,
}

impl TabStart {
    pub(crate) fn of(app: &App, claimed: Claimed) -> Self {
        Self {
            session: Arc::clone(&app.state.session),
            claimed,
            model: app.state.catalog_model().clone(),
            config: app.session_config(),
            permissions: Arc::clone(&app.permissions),
        }
    }
}

/// A session a tab left. Its host holds it until it wrote what the session
/// ended with.
struct Leaving {
    session: MakiId,
    task: AbortOnDropHandle<()>,
    let_go: CancelToken,
}

/// The rows Lua draws anew or answers a click on, each for the chat that asked, see
/// [`App::restored`]. The channel is the tab's and outlives each session of it, so
/// anyone still holding a sender can always deliver.
pub(crate) struct Restored {
    tx: UnboundedSender<Envelope>,
    pub(crate) rx: UnboundedReceiver<Envelope>,
    /// As long-lived, for the tests.
    #[cfg(test)]
    pub(crate) spoken: Spoken,
}

impl Default for Restored {
    fn default() -> Self {
        let (tx, rx) = unbounded_channel();
        Self {
            tx,
            rx,
            #[cfg(test)]
            spoken: Spoken::default(),
        }
    }
}

/// The tab's session on the host. What the tab asks of it (`queue`) goes
/// out per session, so an old one can never take new input, and what it says
/// comes on `host_rx`, so the tab hears no other.
pub(crate) struct TabSession {
    pub(crate) restored: Restored,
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
    /// Fires as `task` ends, however it does.
    let_go: CancelToken,
    leaving: Vec<Leaving>,
}

impl TabSession {
    /// Only the tab's host task lives here, see [`AgentDeps`].
    pub(crate) fn open(start: TabStart, lua_handle: EventHandle, deps: AgentDeps) -> Self {
        attach_session(Restored::default(), start, lua_handle, deps)
    }

    #[cfg(test)]
    pub(crate) fn mcp_reader(&self) -> McpSnapshotReader {
        self.deps.host.mcp_reader()
    }

    pub(crate) fn apply_to_app(&self, app: &mut App) {
        app.mailbox = Some(self.mailbox.clone());
        app.shared_history = Some(Arc::clone(&self.history));
        app.show_saved(self.saved.clone());
        app.plugins = self.plugins.clone();
        app.queue.set_shared(self.queue.clone());
        let restore_tx = EventSender::new(self.restored.tx.clone(), RESTORE_RUNS_FROM);
        app.restore_event_tx = Some(restore_tx.clone());
        for chat in &mut app.chats {
            chat.set_restore_channel(Some(restore_tx.clone()));
        }
    }

    /// Draws the session as its host opened it, right behind [`Self::apply_to_app`].
    pub(crate) fn show_opened(&mut self, app: &mut App) {
        if let Ok(HostUpdate::Resync(told)) = try_recv(&mut self.host_rx) {
            app.show_opened(told);
        }
    }

    /// Connects the session's model again at its next run, which is how a
    /// login or new provider settings reach it.
    pub(crate) fn reconnect(&self, app: &App) {
        self.queue.configure(ConfigChange::Model {
            model: app.state.model.spec(),
        });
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

    /// The tab took another session, a load or a `/new`, which runs on the
    /// host from here on, on the app's settings, permissions and Lua handle,
    /// and the one it had ends. A rewind never comes here: the host cuts
    /// the session it serves.
    pub(crate) fn attach(&mut self, claimed: Claimed, app: &mut App) {
        // Above every run of the session before, so an Esc meant for that one
        // covers nothing here. It lives here so no caller can swap without it.
        app.run_id = app.queue_run().max(self.queue.close()) + 1;
        let new = attach_session(
            mem::take(&mut self.restored),
            TabStart::of(app, claimed),
            app.lua_event_handle.clone(),
            self.deps.clone(),
        );
        let old = mem::replace(self, new);
        // Repoint the app at the new queue before the restored items go in,
        // so they land where the new host serves them.
        self.apply_to_app(app);
        self.show_opened(app);
        app.flush_restored_queue();
        old.cancel_all();
        let session = old.mailbox.session_id();
        let Self {
            task,
            let_go,
            leaving,
            ..
        } = old;
        self.leaving = leaving;
        self.leaving.retain(|left| !left.task.is_finished());
        self.leaving.push(Leaving {
            session,
            task,
            let_go,
        });
    }

    /// Fires once the host of `session` let go of it. `None` for one this tab did
    /// not leave.
    pub(crate) fn leaving(&self, session: MakiId) -> Option<CancelToken> {
        let mut leaving = self.leaving.iter();
        let left = leaving.find(|left| left.session == session)?;
        Some(left.let_go.clone())
    }

    /// The tab of `closed` goes, and its session with it. What that tab left
    /// before still has its end to write.
    pub(crate) fn take_leaving(&mut self, closed: Self) {
        self.leaving.extend(closed.leaving);
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    /// Hand back the host task, dropping every channel so the runtime can
    /// wind down. The caller sends `CancelAll` first and then awaits all
    /// tabs at once via [`join_all`] instead of paying a serial timeout
    /// per tab. What the tab left before and still writes is waited for too.
    pub(crate) fn into_task(self) -> AbortOnDropHandle<()> {
        let Self { task, leaving, .. } = self;
        AbortOnDropHandle::new(tokio::spawn(async move {
            let ended = task.await;
            for left in leaving {
                if let Err(error) = left.task.await {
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
fn attach_session(
    restored: Restored,
    start: TabStart,
    lua_handle: EventHandle,
    deps: AgentDeps,
) -> TabSession {
    #[cfg(test)]
    let restored = {
        let mut restored = restored;
        restored.spoken.listen(&deps.host);
        restored
    };
    let TabStart {
        session: opened,
        claimed: Claimed { claim, is_on_disk },
        model,
        config,
        permissions,
    } = start;
    let id = claim.id();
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
        stored: Arc::clone(&opened),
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
        said: Said::starting(&opened.meta).holding_wakes(),
    }));
    let (updates, host_rx) = unbounded_channel();
    let host = TabHost::new(saved.clone(), (queue_feed, posted), updates);
    #[cfg(test)]
    let host = host.telling_drains(restored.spoken.speaker());
    let (ended, let_go) = CancelToken::new();
    let mut serving = Box::pin(maybe_done(async move {
        let _ended = ended;
        host.serve(session, events).await;
    }));
    // The host has its catch-up ready, so the first step reads all of it, and the tab has the
    // session ahead of its first frame, see [`TabSession::show_opened`].
    let _ = (&mut serving).now_or_never();
    let task = AbortOnDropHandle::new(tokio::spawn(serving));

    TabSession {
        restored,
        host_rx,
        history: mirror,
        deps,
        queue,
        teardown,
        mailbox,
        saved,
        plugins,
        task,
        let_go,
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
    use std::fs;
    use std::panic::panic_any;
    use std::path::{Path, PathBuf};
    use std::slice::from_ref;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::thread;
    use std::time::Instant;

    use crossterm::event::KeyCode;
    use futures::StreamExt;
    use maki_agent::channel::try_recv;
    use maki_agent::headless::Connector;
    use maki_agent::live_session::BACKGROUND_PLAN_WRITE_DENIED;
    use maki_agent::permissions::{LOGIN_RETRY, PermissionAnswer, PermissionCheck, TaggedAnswer};
    use maki_agent::{
        AgentConfig, AgentEvent, AgentInput, AgentMode, AgentSeed, BufferSnapshot, CompactTrigger,
        HostPrompt, InputSource, ModelSlot, SessionControl, SubagentInfo, ToolOutputLines,
        TurnCompleteEvent,
    };
    use maki_config::project::{self, TrustMode};
    use maki_config::{
        Effect, ModelDefaults, PermissionRule, PermissionsConfig, ProjectConfig, SessionDefaults,
        ToolKey, install_model_settings, load_permissions,
    };
    use maki_lua::agent_autocmd::HostEvent;
    use maki_lua::test_support::{
        BundledLoad, load_source_as_bundled, runtime, wait_next, wait_reply,
    };
    use maki_lua::{MoveOutcome, UiAction};
    use maki_protocol::{
        Ask, CancelTarget, Command, Cursor, CursorSide, Image, ListFilter, MessageId,
        Mode as SessionMode, PermissionRule as ToldRule, PermissionRules, PromptInput, QueuedWork,
        QuotaState, RuleEffect, RuleLayer, RunCause, SessionApi, SessionEvent, SessionId,
        SessionView, SubscribeRequest, SubscriptionId, ToolCallId,
    };
    use maki_providers::provider::{BoxFuture, Provider};
    use maki_providers::test_support::isolated_home;
    use maki_providers::{
        AgentError, ContentBlock, ImageMediaType, ImageSource, Message, ModelInfo, ProviderEvent,
        RequestOptions, Role, StreamResponse, TaskEnd, ThinkingConfig, Timeouts, TokenUsage,
    };
    use maki_server::persist::StorageWriter;
    use maki_server::{AttachedStack, HostParams, LocalHost};
    use maki_storage::id::SessionRef;
    use maki_storage::sessions::{
        Effort, SESSIONS_DIR, StoredEffect, StoredThinking, THINKING_ADAPTIVE,
    };
    use maki_storage::usage::{flush, usage_scan};
    use maki_storage::{StateDir, paths};
    use serde_json::json;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::runtime::Runtime;
    use tokio::sync::Mutex as AsyncMutex;
    use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
    use tokio::sync::oneshot;
    use tokio::task::yield_now;
    use tokio::time::timeout;

    use self::harness::{Step, World, answer, call};
    use super::shared_queue::{QueueItem, QueuedInput, mint_key};
    use super::*;
    use crate::OpenSession;
    use crate::app::mode::PlanState;
    use crate::app::tasks::TaskStatus;
    use crate::app::tests::{
        MOVED_ID, RESEARCH_NAME, SLOW_TOOL, WORK_BESIDE, cancel_app, draft_plan, drawn_chats,
        enter_runtime, moved_done, store_work_beside, subagent_info, test_app, tool_start,
        whole_tasks,
    };
    use crate::app::{
        AUTH_EXPIRED_MSG, Attention, Mode, Msg, Notification, QueuedMessage, SubmitOutcome,
        turn_response,
    };
    use crate::chat::Chat;
    use crate::components::command::ParsedCommand;
    use crate::components::keybindings::key as bound;
    use crate::components::permissions_picker::PermissionsPickerAction;
    use crate::components::rewind_picker::RewindEntry;
    use crate::components::{Action, DisplayRole, ExitRequest, Status, key, test_model};
    use crate::event_loop::{RunNotificationState, SessionStatus, SessionTab, follow_host};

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
    const PERMISSIONS_FILE: &str = "permissions.toml";
    const RULE_TOOL: &str = "bash";
    const RULE_SCOPE: &str = "git *";
    const RULE_COMMAND: &str = "git log";
    const STILL_ALLOWED: &str = "the rule went, and its work still runs unasked";
    const OWN_RULES: &str = "a session keeps the rules its own user gave it";
    const NAMES_A_LEVEL: &str = "which level goes with a model is for the host to say";
    const ANSWERS_BACK: &str = "a tab must not answer what another client set";
    const DELEGATE_TOOL: &str = "delegate_probe";
    const DELEGATE_CALL: &str = "toolu_delegate";
    /// The call, its subagent, the session beside the chat and the answer.
    const DELEGATE_ROUNDS: usize = 4;
    const DELEGATE_SOURCE: &str = r#"
maki.api.register_tool({
  name = "delegate_probe",
  description = "Asks a subagent, and a session of the plugin's own",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  handler = function(_, ctx)
    local sub = assert(maki.agent.session(ctx, { name = "Sub" }))
    assert(sub:prompt("look around"))
    sub:close()
    local own = assert(maki.agent.session({ session = ctx:session_id(), name = "Own" }))
    assert(own:prompt("look around"))
    own:close()
    return "asked"
  end,
})
"#;
    const NOT_ONCE: &str = "the ledger must have each round once";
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
    const NOTHING_SAID: &str = "the agent never said what the test waits for";
    const GATE_CLOSED: &str = "the in-flight call is no longer waiting to be released";
    const SEED_NOT_LIVE: &str = "the attached session publishes a seed for the app's session";
    const RUN_ID_NOT_BUMPED_ONCE: &str = "each attach must bump run_id exactly once";
    const FIRST_SENDER_CLOSED: &str = "a sender from before two attaches must still deliver";
    const NEVER_REACHED_IT: &str = "what the user typed never reached the subagent";
    const RESTORED_NOT_ONCE: &str = "the restored item must run in the new session exactly once";
    const MIRROR_NOT_WIRED: &str = "attach wires the live mirror into the app";
    const SEED_SNAPSHOT_SEEN: &str =
        "a checkpoint right after attach must not see the seeded empty snapshot";
    const LOST_ID: &str = "toolu_lost_on_exit";
    const HOST_CWD: &str = "/tmp";
    const LOADED_PROJECT: &str = "/tmp/loaded-project";
    const NOT_LEAVING: &str = "the tab forgot the session it just left";
    const NO_NEW_SESSION: &str = "/new hands its host one new session";
    const NOT_STORED: &str = "the host never stored what its session said";
    const NOT_LET_GO: &str = "the host still holds the session it let go of";
    const TURN_COST: f64 = 0.25;
    const ASKING_CALL: &str = "toolu_asking";
    const ALLOW_ONCE_KEY: char = 'y';
    const OLD_SESSION_HEARD: &str = "the session before the swap still speaks in the new one";
    const HEARD_LATE: &str = "a session said something behind its end";
    const NOT_ASKED: &str = "the host never asked";
    const ASKED_BY_THE_TAB: &str = "only the host's ask may open a prompt";
    const NOT_ANSWERED: &str = "the user's answer never reached the subagent";
    const NOTICES_NOT_RESTORED: &str = "a loaded session's lost work never reached its first run";
    const AGENT_PANIC: &str = "agent loop panicked";
    const BEHIND_ENDED: &str = "a tab that fell behind the host lost its session";
    const OTHER_TAB_MOVED: &str = "a switch in one tab must not move another tab's model";
    const SWITCH_IN_FLIGHT: &str = "a switch posted mid-flight must still land on the next turn";
    const UNREACHABLE: &str = "no provider serves this model";
    const MODEL_NOT_KEPT: &str = "the tab never took back the model the session stayed on";
    const HOST_SILENT: &str = "the host never told what the test waits for";
    const PHONE: &str = "phone";
    const NO_REPLY_LEFT: &str = "the model was asked for more replies than the test has";
    const LOGIN_LAPSED: &str = "the token expired";
    const UNAUTHORIZED: u16 = 401;
    const STORED_INPUT: u64 = 70_000;
    const SPEND_LOST: &str = "a resume counts on from what the file says was spent";
    const READS_IDLE: &str = "the tab reads as idle while the session works";
    const NO_OUTPUT: &str = "the call ended with an output";
    const NOTHING_TO_STOP: &str = "no host update here ends a task";
    const NOT_HEARD: &str = "plugins never heard what the test waits for";
    const NEVER_FELL_BEHIND: &str = "the test needs a tab the host's log left behind";
    const NOT_ASKED_TO_CUT: &str = "the tab asks the host for one cut";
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
            open: OpenSession,
            _config: AgentConfig,
            _tool_output_lines: ToolOutputLines,
            permissions: &Arc<PermissionManager>,
            lua_handle: EventHandle,
            deps: AgentDeps,
        ) -> Self {
            let model = model_slot.load().model.clone();
            let (session, claimed) = open.split();
            let start = TabStart {
                session: Arc::new(session),
                claimed,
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
            Self::open(start, lua_handle, deps)
        }

        /// The harness's way to load a session into the tab, see
        /// [`TabSession::attach`]. The tab's sessions keep connecting the way
        /// [`Self::spawn`] set up, so the slot it hands again changes nothing.
        pub(crate) fn respawn(
            &mut self,
            claimed: Claimed,
            _model_slot: &Arc<ArcSwap<ModelSlot>>,
            _config: AgentConfig,
            _tool_output_lines: ToolOutputLines,
            app: &mut App,
            _reason: Respawn,
        ) {
            self.attach(claimed, app);
        }
    }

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
    pub(crate) fn test_deps() -> AgentDeps {
        deps_on(host_params())
    }

    /// Its tabs go by the permissions files of `project`.
    fn deps_under(project: ProjectConfig) -> AgentDeps {
        let config = load_permissions(&project);
        let permissions = PermissionManager::new(config, HOST_CWD.into(), project, Arc::default());
        deps_with(host_params(), Arc::new(permissions))
    }

    fn host_params() -> HostParams {
        HostParams::attached(StateDir::from_path(env::temp_dir()))
    }

    fn deps_on(params: HostParams) -> AgentDeps {
        deps_with(params, test_permissions())
    }

    fn deps_with(params: HostParams, permissions: Arc<PermissionManager>) -> AgentDeps {
        let stack = AttachedStack {
            config: AgentConfig::default(),
            tool_output_lines: ToolOutputLines::default(),
            permissions,
            mcp: None,
            timeouts: Timeouts::default(),
            model_policy: Arc::default(),
            defaults: SessionDefaults::default(),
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
        let mut session = AppSession::new(&test_model().spec(), HOST_CWD);
        session.replace_messages(initial_history);
        TabSession::spawn(
            model_slot,
            OpenSession::claimed(session, &StateDir::from_path(env::temp_dir())),
            AgentConfig::default(),
            ToolOutputLines::default(),
            &test_permissions(),
            EventHandle::disconnected_for_test(),
            deps,
        )
    }

    /// The host takes over the session the tab shows.
    fn attach_own(handles: &mut TabSession, app: &mut App) {
        let claimed = app.claim_alone();
        handles.attach(claimed, app);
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

    /// The host read all that was sent to it so far. Only then can the run in flight take
    /// a prompt typed behind it. The summary it asks for waits its turn in the same channel.
    fn until_host_read(handles: &TabSession) {
        let live = ListFilter {
            live_only: true,
            ..ListFilter::default()
        };
        let listed = runtime().block_on(handles.deps.host.api().list(live));
        assert!(!listed.expect(HOST_SILENT).is_empty(), "{HOST_SILENT}");
    }

    /// What the agents of the tab say next, whichever session it is of.
    fn next_said(handles: &mut TabSession) -> Envelope {
        let said = wait_next(&mut handles.restored.spoken.rx, LONG_TIMEOUT);
        said.expect(NOTHING_SAID).1
    }

    /// Where the agent of the tab's session speaks, as Lua keeps it.
    fn stream_of(handles: &TabSession) -> EventSender {
        let seed = AgentSeed::live(handles.mailbox.session_id()).expect(SEED_NOT_LIVE);
        seed.events.clone()
    }

    /// The failed turn's `Error` is what says the run is over. Queue the next
    /// prompt before it and the running turn swallows it as an interrupt, so
    /// the second request never happens.
    fn await_turn_end(handles: &mut TabSession) {
        loop {
            let envelope = next_said(handles);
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
        attach_own(&mut handles, &mut app);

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
        let first_sender = EventSender::new(handles.restored.tx.clone(), RESTORE_RUNS_FROM);

        let mut app = test_app();
        let run_id_before = app.run_id;
        attach_own(&mut handles, &mut app);
        assert_eq!(app.run_id, run_id_before + 1, "{RUN_ID_NOT_BUMPED_ONCE}");

        app.state.session_mut().meta.queued_messages = vec![RESTORED_TEXT.into()];
        attach_own(&mut handles, &mut app);
        assert_eq!(app.run_id, run_id_before + 2, "{RUN_ID_NOT_BUMPED_ONCE}");

        first_sender
            .send(AgentEvent::TextDelta {
                text: PROBE_TEXT.into(),
            })
            .expect(FIRST_SENDER_CLOSED);
        let probe = try_recv(&mut handles.restored.rx).expect(FIRST_SENDER_CLOSED);
        assert!(matches!(probe.event, AgentEvent::TextDelta { text } if text == PROBE_TEXT));

        let mut drained = false;
        let mut consumed = 0;
        while !drained {
            let envelope = next_said(&mut handles);
            match envelope.event {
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
        let message = Message::user(RESUMED_HISTORY_TEXT.into());
        app.state.session_mut().push_message(message);
        attach_own(&mut handles, &mut app);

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
            duration_ms: 0,
            ttft_ms: None,
        }))
    }

    /// What the session before left running may go on past the swap. None of that is a
    /// row, a bill or news of the new one.
    #[test]
    fn a_session_swapped_in_hears_only_its_own_runs() {
        let _runtime = enter_runtime();
        let (mut handles, _model_slot) = stub_spawn();
        let mut app = test_app();
        let left = stream_of(&handles);
        load_blank(&mut app, &mut handles);

        for event in [text(PROBE_TEXT), billed_turn()] {
            let _ = left.send(event);
        }
        let own = AgentEvent::Notice {
            text: RESTORED_TEXT.into(),
        };
        stream_of(&handles).send(own).unwrap();
        let said = told_until(&mut handles, |update| is_noticed(update, RESTORED_TEXT));
        take(&mut app, &handles, said);
        let probe = PROBE_TEXT.to_owned();
        assert!(!texts(&mut app).contains(&probe), "{OLD_SESSION_HEARD}");
        assert_eq!(app.state.cost, None, "{OLD_SESSION_HEARD}");

        // The host of the session bills it.
        let told = SessionView::default();
        app.saved.record(&billed_turn(), None, &told);
        for event in [text(PROBE_TEXT), billed_turn()] {
            let envelope = Envelope {
                event,
                subagent: None,
                run_id: app.run_id,
            };
            app.hear(envelope, |_| {});
        }
        app.main_chat().flush();
        assert_eq!(app.main_chat().last_message_text(), PROBE_TEXT);
        assert_eq!(app.state.cost, Some(TURN_COST));
    }

    /// Lua keeps senders of a session until it collects them. The session ends all the
    /// same, behind all it said, and its tab with it. What comes later reaches nobody.
    #[test]
    fn a_tab_ends_with_the_events_of_its_session() {
        let _runtime = enter_runtime();
        let (mut handles, _model_slot) = stub_spawn();
        let kept = stream_of(&handles);
        let say = |text: &str| kept.send(AgentEvent::Notice { text: text.into() });
        say(FIRST_ANSWER).unwrap();
        handles.cancel_all();

        let ends = |event: &SessionEvent| matches!(event, SessionEvent::SessionEnded { .. });
        let told = told_until(&mut handles, |update| is_told(update, ends));
        let _ = say(LAST_ANSWER);
        assert!(told.iter().any(|update| is_noticed(update, FIRST_ANSWER)));

        let let_go = handles.let_go.clone();
        let ended = async { timeout(LONG_TIMEOUT, let_go.cancelled()).await };
        runtime().block_on(ended).expect(NOT_LET_GO);
        while let Ok(update) = try_recv(&mut handles.host_rx) {
            assert!(!is_noticed(&update, LAST_ANSWER), "{HEARD_LATE}");
        }
    }

    /// Runs a prompt typed in `app` on the host, and hands over all the agent
    /// said until the host had nothing left to run.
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
            let envelope = next_said(&mut world.handles);
            if matches!(envelope.event, AgentEvent::QueueDrained) {
                return said;
            }
            said.push(envelope);
        }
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

    /// All the tab is told up to the first update `is_last` picks.
    fn told_until(
        handles: &mut TabSession,
        is_last: impl Fn(&HostUpdate) -> bool,
    ) -> Vec<HostUpdate> {
        let mut told = Vec::new();
        loop {
            let update = wait_next(&mut handles.host_rx, LONG_TIMEOUT).expect(HOST_SILENT);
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
    fn take(app: &mut App, handles: &TabSession, told: Vec<HostUpdate>) -> RunNotificationState {
        let mut notifications = RunNotificationState::default();
        for update in told {
            let actions = follow_host(app, &handles.queue, &mut notifications, update);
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
        if let Action::SendMessage(input) = action {
            app.queue.send(QueuedInput {
                text: input.message.clone(),
                input: *input,
                run_id: app.run_id,
                displayed: true,
            });
        }
    }

    /// Esc on the run the tab follows.
    fn esc(app: &mut App, handles: &TabSession) {
        let cut = app.queue_run();
        cancel_app(app);
        handles.queue.cancel_through(cut);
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

    fn tab_of(world: &World) -> App {
        let mut app = test_app();
        world.handles.apply_to_app(&mut app);
        app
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
        let mut hosted = tab_of(&world);
        let mut shimmed = test_app();
        for app in [&mut hosted, &mut shimmed] {
            submit(app, FIRST_PROMPT, Vec::new());
        }
        let _ = world.next_request();
        for app in [&mut hosted, &mut shimmed] {
            submit(app, SECOND_PROMPT, vec![picture()]);
        }
        until_host_read(&world.handles);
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

        while let Ok((_, envelope)) = try_recv(&mut world.handles.restored.spoken.rx) {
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
        assert_eq!(hosted.state.token_usage, shimmed.state.token_usage);
        assert_eq!(hosted.state.cost, shimmed.state.cost);
        assert_eq!(
            hosted.state.session.tool_outputs().len(),
            shimmed.state.session.tool_outputs().len()
        );
    }

    /// An output can be megabytes, so the folds of the host and the tab share
    /// one, and the row shows the one the session keeps.
    #[test]
    fn an_output_is_shared_by_all_that_hold_it() {
        let mut world = world([echo(), Step::new(answer(FIRST_ANSWER))]);
        let mut app = tab_of(&world);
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
        let stored = &app.state.session.tool_outputs()[ECHO_CALL];
        assert!(Arc::ptr_eq(&shown, stored));
    }

    /// `/usage` asks it, and so does each reload.
    #[test]
    fn the_quota_of_a_tab_comes_from_its_host() {
        let mut world = world([Step::new(answer(FIRST_ANSWER))]);
        let mut app = tab_of(&world);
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
        assert!(app.execute_command(command, 0).is_empty());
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
        let mut app = tab_of(&world);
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
        fn attach(handles: &'a TabSession) -> Self {
            let host = handles.deps.host.api();
            let request = SubscribeRequest {
                session: SessionId(handles.mailbox().session_id().to_string()),
                subscriber: Subscriber {
                    client: ClientInfo {
                        name: PHONE.into(),
                        version: String::new(),
                        kind: ClientKind::Acp,
                    },
                    ..tui_subscriber()
                },
                resume: None,
                rebind: None,
            };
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
        let mut app = tab_of(&world);
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let _ = world.next_request();

        send(&world, &mut app);
        until_host_read(&world.handles);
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

    /// A local tab shows it as one on another host does.
    #[test]
    fn a_prompt_of_another_client_waits_in_the_panel_until_its_run() {
        let (release, hold) = unbounded_channel();
        let steps = [
            Step::new(answer(FIRST_ANSWER)).held(hold),
            Step::new(answer(LAST_ANSWER)).streaming(LAST_ANSWER),
        ];
        let mut world = world(steps);
        let mut app = tab_of(&world);
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let _ = world.next_request();
        Phone::attach(&world.handles).prompt();
        let is_phones = |work: &QueuedWork| matches!(work, QueuedWork::Prompt { input, .. } if input.text == SECOND_PROMPT);
        let said = told_until(&mut world.handles, |update| {
            is_told(
                update,
                |event| matches!(event, SessionEvent::Queue { items } if items.iter().any(|queued| is_phones(&queued.work))),
            )
        });
        let _ = take(&mut app, &world.handles, said);
        let rows = app.queue.panel_entries(app.told());
        let rows = rows.iter().map(|row| (&*row.text, row.client.is_some()));
        assert_eq!(rows.collect::<Vec<_>>(), [(SECOND_PROMPT, true)]);

        release.send(()).expect(GATE_CLOSED);
        let said = told_until(&mut world.handles, is_nth_end(2));
        let _ = take(&mut app, &world.handles, said);
        assert_eq!(app.queue.panel_len(app.told()), 0);
    }

    /// Hears the host up to the update `is_last` picks. The tab has to read as
    /// busy all along, and as in a turn for as long as the host has a run open.
    fn stay_busy_until(
        app: &mut App,
        handles: &mut TabSession,
        is_last: impl Fn(&HostUpdate) -> bool,
    ) {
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
        world.handles.queue.sync_hold(false);
        let session = world.handles.mailbox().session_id();
        SessionMailbox::notify(session, PROBE_TEXT.into(), None, true).unwrap();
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
        let mut app = tab_of(&world);
        app.state.session_mut().id = world.handles.mailbox().session_id();
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let _ = world.next_request();
        app.queue_compact(CompactTrigger::Manual(None));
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
        let mut app = tab_of(&world);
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
        let mut app = tab_of(&world);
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
        let mut app = tab_of(&world);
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

    /// The host says nothing is left to run right behind the last end, and only
    /// then the plan is the one to approve.
    #[test]
    fn a_drained_queue_offers_the_plan() {
        let steps = [
            Step::new(answer(FIRST_ANSWER)),
            Step::new(answer(LAST_ANSWER)),
        ];
        let mut world = world(steps);
        let mut app = tab_of(&world);
        let _dir = draft_plan(&mut app, PROBE_TEXT);
        for (prompt, reply) in [(FIRST_PROMPT, FIRST_ANSWER), (SECOND_PROMPT, LAST_ANSWER)] {
            submit(&mut app, prompt, Vec::new());
            let said = told_until(&mut world.handles, is_drained(app.run_id));
            let mut notifications = take(&mut app, &world.handles, said);

            assert_eq!(app.attention(), Some(Attention::PlanReady));
            let response = Some(reply.to_owned());
            assert_eq!(
                notifications.reconcile(&SessionStatus::Idle),
                Some(Notification::TurnComplete { response })
            );
        }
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
        let mut app = tab_of(&world);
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
        until_stored(&mut app, |session| session.messages().len() > 2);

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

    /// The host stores what it heard a moment after it told of it.
    fn until_stored(app: &mut App, has: impl Fn(&AppSession) -> bool) {
        let deadline = Instant::now() + LONG_TIMEOUT;
        while !has(&app.state.session) {
            assert!(Instant::now() < deadline, "{NOT_STORED}");
            thread::yield_now();
            app.refresh();
        }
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
        let mut app = tab_of(&world);
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let said = told_until(&mut world.handles, is_drained(app.run_id));
        let _ = take(&mut app, &world.handles, said);
        submit(&mut app, SECOND_PROMPT, Vec::new());
        for _ in 0..2 {
            let _ = world.next_request();
        }
        until_stored(&mut app, |session| session.messages().len() > 2);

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
        until_host_read(&world.handles);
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
        let mut app = tab_of(&world);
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
        let (provider, reported, _release) = gated_recorder();
        let cell = Arc::new(ArcSwap::new(slot(MODEL_A, &provider)));
        let mut params = host_params();
        params.settings.feed_capacity = NO_FEED_ROOM;
        params.settings.retained_events = 0;
        let mut handles = spawn_with(&cell, Vec::new(), deps_on(params));
        let mut app = test_app();
        handles.apply_to_app(&mut app);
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
            let UiAction::Flash(flash) = action else {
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
        let mut app = tab_of(&world);
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let _ = world.next_request();
        queue_behind(&world, &mut app);
        release.send(()).expect(GATE_CLOSED);
        let _ = told_until(&mut world.handles, is_nth_end(2));
        world.host.event_handle().fire(
            Some(&world.handles.mailbox.session_id()),
            HostEvent::SessionReset {},
        );

        let id = world.handles.mailbox.session_id();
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
        let mut app = tab_of(&world);
        let id = world.handles.mailbox.session_id();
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

    /// A `TurnEnd` handler that submits a prompt starts a run with it, as the prompt
    /// waits until the tab heard of the end too. A host that hangs holds no plugin up
    /// for good.
    #[test]
    fn what_plugins_ask_for_waits_for_the_end_they_heard() {
        let mut world = world([Step::new(answer(FIRST_ANSWER))]);
        let mut app = tab_of(&world);
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let said = told_until(&mut world.handles, is_drained(app.run_id));
        let mut tab = SessionTab::new(app, world.handles);
        let now = Instant::now();

        assert!(tab.holds_plugins_up(now));
        assert!(!tab.holds_plugins_up(now + LONG_TIMEOUT));
        for update in said {
            tab.follow(update);
        }
        assert!(!tab.holds_plugins_up(now));
        let typed = QueuedMessage {
            text: SECOND_PROMPT.into(),
            images: Vec::new(),
        };
        let sent = tab.app.submit_prompt(typed);
        assert!(matches!(sent, SubmitOutcome::Started(_)));
    }

    /// The restored prompt starts a run by itself, and shows once it does. What
    /// the session before still says goes with its channel.
    #[test]
    fn a_loaded_session_draws_its_own_events_alone() {
        let steps = [
            Step::new(answer(FIRST_ANSWER)).streaming(FIRST_ANSWER),
            Step::new(answer(LAST_ANSWER)).streaming(LAST_ANSWER),
        ];
        let mut world = world(steps);
        let mut app = tab_of(&world);
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let _ = world.next_request();

        let mut session = AppSession::new(&test_model().spec(), HOST_CWD);
        session.push_message(Message::user(RESUMED_HISTORY_TEXT.into()));
        session.meta.queued_messages = vec![RESTORED_TEXT.into()];
        let storage = StateDir::from_path(env::temp_dir());
        let open = OpenSession::claimed(session, &storage);
        let history = app.apply_loaded_session(open, &test_model());
        world.handles.attach(history, &mut app);
        assert!(app.is_working(), "{RESTORED_NOT_ONCE}");
        let said = told_until(&mut world.handles, is_drained(app.run_id));
        take(&mut app, &world.handles, said);

        let expected = [RESUMED_HISTORY_TEXT, RESTORED_TEXT, LAST_ANSWER];
        assert_eq!(texts(&mut app), expected, "{OLD_SESSION_HEARD}");
        assert_eq!(app.status, Status::Idle);
    }

    fn load_blank(app: &mut App, handles: &mut TabSession) -> MakiId {
        let open = OpenSession::fresh(&test_model().spec(), HOST_CWD, &app.storage);
        let id = open.session.id;
        let history = app.apply_loaded_session(open, &test_model());
        handles.attach(history, app);
        id
    }

    /// The user answers the ask of the one guarded call the model makes, with `keys`.
    /// Returns once the queue drained.
    fn run_guarded(app: &mut App, world: &mut World, keys: [char; 2]) {
        submit(app, FIRST_PROMPT, Vec::new());
        let said = told_until(&mut world.handles, |update| {
            matches!(update, HostUpdate::Ask { .. })
        });
        take(app, &world.handles, said);
        let press = |typed| app.update(Msg::Key(key(KeyCode::Char(typed))));
        let answers = keys.into_iter().flat_map(press);
        for action in answers.collect::<Vec<_>>() {
            let Action::AnswerAsk { ask, answer } = action else {
                panic!("{NOT_ANSWERED}");
            };
            world.handles.queue.answer(ask, answer);
        }
        let said = told_until(&mut world.handles, is_drained(app.run_id));
        take(app, &world.handles, said);
    }

    /// The user allows a tool for the session, types `/new` and denies it there. What
    /// the old session still does goes by its own answer, and so do both files. Nobody
    /// trusts the folder, so the deny stays with its session and is saved nowhere else.
    #[test]
    fn each_session_of_a_tab_has_rules_of_its_own() {
        let guarded = || {
            let input = json!({ "target": GUARDED_TOOL });
            Step::new(call(GUARDED_CALL, GUARDED_TOOL, input))
        };
        let steps = vec![
            guarded(),
            Step::new(answer(FIRST_ANSWER)),
            guarded(),
            Step::new(answer(LAST_ANSWER)),
        ];
        let mut world = World::start(GUARDED_TOOL, GUARDED_SOURCE, steps);
        let mut app = tab_of(&world);
        let folder = TempDir::new().unwrap();
        app.permissions = Arc::new(PermissionManager::new(
            PermissionsConfig::default(),
            folder.path().to_path_buf(),
            ProjectConfig::discover(folder.path()),
            Arc::default(),
        ));
        let allows = load_blank(&mut app, &mut world.handles);
        run_guarded(&mut app, &mut world, ['s', 'y']);
        let left = Arc::clone(&app.permissions);

        let actions = type_line(&mut app, "/new!");
        let Ok([Action::NewSession(claimed)]) = <[Action; 1]>::try_from(actions) else {
            panic!("{NO_NEW_SESSION}");
        };
        world.handles.attach(claimed, &mut app);
        let denies = app.state.session.id;
        assert_ne!(allows, denies);
        run_guarded(&mut app, &mut world, ['d', 'y']);
        app.checkpoint();

        let tool = ToolKey::native(GUARDED_TOOL);
        let goes_on = left.check(&tool, GUARDED_TOOL, None);
        assert!(
            matches!(goes_on, PermissionCheck::Allowed),
            "{OWN_RULES}: {goes_on:?}"
        );
        load_blank(&mut app, &mut world.handles);
        for (session, effect) in [(allows, StoredEffect::Allow), (denies, StoredEffect::Deny)] {
            if let Some(let_go) = world.handles.leaving(session) {
                runtime().block_on(let_go.cancelled());
            }
            let stored = OpenSession::load(session, &app.storage).expect(NOT_LET_GO);
            let rules = stored.session.meta.session_rules.iter();
            let effects: Vec<_> = rules.map(|rule| rule.effect).collect();
            assert_eq!(effects, [effect], "{OWN_RULES}");
        }
    }

    /// A tab of `deps` on a session of its own.
    fn tab_under(deps: &AgentDeps) -> (App, TabSession) {
        let mut handles = spawn_with(&stub_slot(), Vec::new(), deps.clone());
        let mut app = test_app();
        app.permissions = deps.host.permissions();
        load_blank(&mut app, &mut handles);
        (app, handles)
    }

    /// Hears the host up to the next list of rules, which it returns.
    fn rules_told(app: &mut App, handles: &mut TabSession) -> PermissionRules {
        let is_list = |event: &SessionEvent| matches!(event, SessionEvent::PermissionRules(_));
        let said = told_until(handles, |update| is_told(update, is_list));
        take(app, handles, said);
        app.told().permission_rules.clone().expect(HOST_SILENT)
    }

    fn list_rules(app: &mut App, handles: &mut TabSession) -> Vec<ToldRule> {
        let command = ParsedCommand {
            name: "/permissions".into(),
            args: String::new(),
            bang: false,
        };
        assert!(app.execute_command(command, 0).is_empty());
        rules_told(app, handles).rules
    }

    fn told_rule(layer: RuleLayer) -> ToldRule {
        ToldRule {
            layer,
            tool: RULE_TOOL.into(),
            scope: Some(RULE_SCOPE.into()),
            effect: RuleEffect::Allow,
        }
    }

    /// The run goes on, no reload comes, and no other tab goes by the rule any more.
    #[test]
    fn removing_a_saved_rule_stops_no_run_and_reaches_every_tab() {
        let _home = isolated_home();
        let config = paths::config_dir().unwrap();
        fs::create_dir_all(&config).unwrap();
        let file = config.join(PERMISSIONS_FILE);
        fs::write(
            &file,
            format!("[{RULE_TOOL}]\nallow = [\"{RULE_SCOPE}\"]\n"),
        )
        .unwrap();
        let _runtime = enter_runtime();
        let cwd = TempDir::new().unwrap();
        let trusted = project::resolve_noninteractive(cwd.path(), TrustMode::Session);
        let deps = deps_under(trusted.project_config);
        let (mut app, mut handles) = tab_under(&deps);
        let (mut beside, mut its_handles) = tab_under(&deps);
        let saved = told_rule(RuleLayer::Global);
        assert_eq!(list_rules(&mut beside, &mut its_handles), from_ref(&saved));
        submit(&mut app, FIRST_PROMPT, Vec::new());
        assert_eq!(list_rules(&mut app, &mut handles), [saved]);

        let remove = bound::DELETE.to_key_event();
        for pressed in [key(KeyCode::Down), key(KeyCode::Down), remove, remove] {
            assert!(app.update(Msg::Key(pressed)).is_empty());
        }

        assert!(rules_told(&mut app, &mut handles).rules.is_empty());
        assert!(rules_told(&mut beside, &mut its_handles).rules.is_empty());
        assert!(app.is_working());
        assert_eq!(app.exit_request, ExitRequest::None);
        let tool = ToolKey::native(RULE_TOOL);
        for app in [&app, &beside] {
            let check = app.permissions.check(&tool, RULE_COMMAND, None);
            assert!(
                matches!(check, PermissionCheck::NeedsPrompt { .. }),
                "{STILL_ALLOWED}: {check:?}"
            );
        }
        let left = fs::read_to_string(file).unwrap();
        assert!(!left.contains(RULE_SCOPE), "{left}");
    }

    /// Nothing else happens in the tab that would have its session stored. A rule that is
    /// gone already is refused, and the user hears so.
    #[test]
    fn a_session_rule_removed_in_an_idle_tab_is_stored_without() {
        let _runtime = enter_runtime();
        let (mut app, mut handles) = tab_under(&test_deps());
        app.permissions.add_session_rule(PermissionRule {
            tool: ToolKey::native(RULE_TOOL),
            scope: Some(RULE_SCOPE.into()),
            effect: Effect::Allow,
        });
        let own = told_rule(RuleLayer::Session);
        assert_eq!(list_rules(&mut app, &mut handles), from_ref(&own));
        // The host stores what a step changed before it takes the next one.
        let stored = |app: &App, handles: &TabSession| {
            let _ = Phone::attach(handles);
            let stored = app.saved.session().expect(NOT_STORED);
            stored.meta.session_rules.len()
        };
        assert_eq!(stored(&app, &handles), 1);

        app.handle_permissions_action(PermissionsPickerAction::Delete(own.clone()));

        assert!(rules_told(&mut app, &mut handles).rules.is_empty());
        assert_eq!(stored(&app, &handles), 0);

        app.handle_permissions_action(PermissionsPickerAction::Delete(own));
        let refused = |update: &HostUpdate| matches!(update, HostUpdate::Refused { .. });
        let said = told_until(&mut handles, refused);
        take(&mut app, &handles, said);
        assert!(app.flash_text().is_some());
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
        let (mut handles, _model_slot) = stub_spawn();
        let mut app = test_app();
        load_blank(&mut app, &mut handles);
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

    /// `provider.models` names a level for both models. The tab says the model alone and
    /// shows what its host makes of that.
    #[test_case(None, Effort::Low ; "of_the_config")]
    #[test_case(Some(Effort::Medium), Effort::Medium ; "of_the_user")]
    fn a_tab_never_names_a_level_the_user_did_not_pick(picked: Option<Effort>, level: Effort) {
        let _runtime = enter_runtime();
        let named = |level| ModelDefaults {
            thinking: Some(StoredThinking::Effort { level }),
            context_window: None,
        };
        let levels = [
            (test_model().spec(), named(Effort::High)),
            (SPEC_B.to_owned(), named(Effort::Low)),
        ];
        install_model_settings(None, levels.into());
        let (mut handles, _model_slot) = stub_spawn();
        let mut app = test_app();
        load_blank(&mut app, &mut handles);
        if let Some(picked) = picked {
            app.set_thinking(picked.as_str()).unwrap();
        }

        let model = SPEC_B.to_owned();
        app.change(ConfigChange::Model { model });
        assert_eq!(app.state.model.spec(), SPEC_B);
        let on_b = |update: &HostUpdate| {
            is_told(
                update,
                |event| matches!(event, SessionEvent::Config { config } if config.model == SPEC_B),
            )
        };
        let mut announced = 0;
        while app.is_switching() {
            let is_config = |update: &HostUpdate| matches!(update, HostUpdate::Config { .. });
            let said = told_until(&mut handles, is_config);
            announced += said.iter().filter(|update| on_b(update)).count();
            take(&mut app, &handles, said);
        }
        assert_eq!(app.state.thinking, ThinkingConfig::Effort(level));

        app.sync_host();
        app.set_title(NAMED.into());
        let said = told_until(&mut handles, |update| {
            is_told(update, |event| matches!(event, SessionEvent::Title { .. }))
        });
        announced += said.iter().filter(|update| on_b(update)).count();
        assert_eq!(announced, 1, "{NAMES_A_LEVEL}");
        let told = Phone::attach(&handles).view.config;
        assert_eq!(told, Some(app.session_config()));
    }

    /// The folder was gone by the time the host looked. Another client moves the session on.
    #[test]
    fn a_folder_the_host_refused_hides_no_later_one() {
        let _runtime = enter_runtime();
        let (mut handles, _model_slot) = stub_spawn();
        let mut app = test_app();
        load_blank(&mut app, &mut handles);
        let gone = TempDir::new().unwrap().path().to_path_buf();
        app.saved.move_to(gone.to_string_lossy().into_owned());
        app.queue.set_cwd(gone);
        let _ = told_until(&mut handles, |update| {
            matches!(update, HostUpdate::Refused { .. })
        });

        let folder = env::temp_dir().canonicalize().unwrap();
        let phone = Phone::attach(&handles);
        phone.send(Command::SetCwd {
            cwd: folder.clone(),
        });
        let stored = app.saved.session().unwrap();
        assert_eq!(Path::new(&stored.cwd), folder);
    }

    /// The host writes what it hears, so an empty box on the way would cost the draft if
    /// the process died right then.
    #[test]
    fn a_stored_draft_is_never_said_to_be_empty() {
        let _runtime = enter_runtime();
        let (mut handles, _model_slot) = stub_spawn();
        let mut app = test_app();
        let mut session = AppSession::new(&test_model().spec(), HOST_CWD);
        session.push_message(Message::user(RESUMED_HISTORY_TEXT.into()));
        session.meta.input_draft = Some(DRAFT.into());
        let open = OpenSession::claimed(session, &app.storage);
        let claimed = app.apply_loaded_session(open, &test_model());
        app.sync_host_now();
        handles.attach(claimed, &mut app);
        app.sync_host_now();
        app.set_title(NAMED.into());

        let is_named =
            |event: &SessionEvent| matches!(event, SessionEvent::Title { title } if title == NAMED);
        let said = told_until(&mut handles, |update| is_told(update, is_named));
        let is_other = |event: &SessionEvent| matches!(event, SessionEvent::Draft { text, .. } if text != DRAFT);
        assert!(!said.iter().any(|update| is_told(update, is_other)));
        assert_eq!(Phone::attach(&handles).view.draft, DRAFT);
    }

    /// The process is in the folder by then, so all the user gets is why the session
    /// does not say so.
    #[test]
    fn a_folder_the_host_refuses_is_told() {
        let _runtime = enter_runtime();
        let (mut handles, _model_slot) = stub_spawn();
        let mut app = test_app();
        load_blank(&mut app, &mut handles);
        let gone = TempDir::new().unwrap().path().join(LOST_ID);
        app.queue.set_cwd(gone);
        let refused = |update: &HostUpdate| matches!(update, HostUpdate::Refused { .. });
        let said = told_until(&mut handles, refused);
        take(&mut app, &handles, said);
        assert!(app.flash_text().is_some());
    }

    /// After a stop the tab shows the task as ended, so the user can delete it, while
    /// its work still winds down. The host forgets it once that is over, and nothing
    /// brings it back.
    #[test]
    fn a_deleted_task_that_still_stops_does_not_come_back() {
        let _runtime = enter_runtime();
        let (mut handles, _model_slot) = stub_spawn();
        let mut app = test_app();
        load_blank(&mut app, &mut handles);
        let (stream, run_id) = (stream_of(&handles), app.run_id);
        let say = |event| {
            let envelope = Envelope {
                event,
                subagent: None,
                run_id,
            };
            stream.send_envelope(envelope).unwrap();
        };
        say(tool_start(MOVED_ID, SLOW_TOOL));
        say(moved_done(MOVED_ID));
        let moved = |event: &SessionEvent| matches!(event, SessionEvent::ToolCall { call } if call.moved_at.is_some());
        let said = told_until(&mut handles, |update| is_told(update, moved));
        take(&mut app, &handles, said);
        app.stop_task(MOVED_ID).unwrap();
        app.remove_task(MOVED_ID).unwrap();
        app.sync_host();
        let call = ToolCallId(MOVED_ID.into());
        let view = Phone::attach(&handles).view;
        assert!(!view.is_forgotten(&call, None), "{MOVED_ID}");

        say(AgentEvent::MovedCallEnded {
            id: MOVED_ID.into(),
            end: TaskEnd::Cancelled,
            done: None,
        });
        let ended = |event: &SessionEvent| matches!(event, SessionEvent::ToolCall { call } if call.ended_at.is_some());
        let said = told_until(&mut handles, |update| is_told(update, ended));
        take(&mut app, &handles, said);
        let forgotten = |event: &SessionEvent| matches!(event, SessionEvent::TaskForgotten { call, .. } if call.0 == MOVED_ID);
        let said = told_until(&mut handles, |update| is_told(update, forgotten));
        take(&mut app, &handles, said);
        assert!(app.told().is_forgotten(&call, None));
        assert!(app.tracked().is_empty());
    }

    /// The host has the inbox of a session a plugin opened beside the chat like that of
    /// any subagent. The tab hears of it from the host's stream alone, takes a message for
    /// it to the host, and shows what waits there.
    #[test]
    fn a_message_for_a_plugins_own_session_goes_through_its_host() {
        let _runtime = enter_runtime();
        let (mut handles, _model_slot) = stub_spawn();
        let mut app = test_app();
        load_blank(&mut app, &mut handles);
        let control = Arc::new(SessionControl::default());
        let info = SubagentInfo {
            control: Arc::clone(&control),
            ..subagent_info(HELPER_CALL, RESEARCH_NAME)
        };
        let envelope = Envelope {
            event: text(HELPER_ANSWER),
            subagent: Some(info),
            run_id: app.run_id,
        };
        stream_of(&handles).send_envelope(envelope).unwrap();
        let opened = |event: &SessionEvent| matches!(event, SessionEvent::Subagent { .. });
        let said = told_until(&mut handles, |update| is_told(update, opened));
        take(&mut app, &handles, said);

        app.focus_task(HELPER_CALL).unwrap();
        type_line(&mut app, SECOND_PROMPT);

        // A timeout needs the runtime as it is made.
        let arrived = async { timeout(LONG_TIMEOUT, control.wait_nonempty()).await };
        runtime().block_on(arrived).expect(NEVER_REACHED_IT);
        assert_eq!(control.texts(), [SECOND_PROMPT]);
        let shown = app.chats[1].control.as_ref().unwrap();
        assert!(Arc::ptr_eq(shown, &control));
    }

    /// Every round of the tab's session has one row in its ledger: its runs', its
    /// subagents', those of a session a plugin opened beside it and its
    /// compactions'. Opening it again adds none.
    #[test]
    fn every_round_of_a_tab_is_in_its_ledger_once() {
        let mut steps = vec![Step::new(call(DELEGATE_CALL, DELEGATE_TOOL, json!({})))];
        steps.extend((0..DELEGATE_ROUNDS + 2).map(|_| Step::new(answer(LAST_ANSWER))));
        let mut world = World::start(ECHO_PLUGIN, DELEGATE_SOURCE, steps);
        let state = TempDir::new().unwrap();
        let storage = StateDir::from_path(state.path().to_path_buf());
        world.handles.deps = AgentDeps {
            connector: world.handles.deps.connector.clone(),
            ..deps_on(HostParams::attached(storage))
        };
        let mut app = tab_of(&world);
        let id = load_blank(&mut app, &mut world.handles);
        let ledger = || {
            runtime().block_on(flush());
            let mut rows = usage_scan(&state.path().join(SESSIONS_DIR)).unwrap();
            rows.remove(&id).unwrap_or_default()
        };
        let run = |app: &mut App, world: &mut World, prompt| {
            submit(app, prompt, Vec::new());
            let said = told_until(&mut world.handles, is_drained(app.run_id));
            take(app, &world.handles, said);
        };

        run(&mut app, &mut world, FIRST_PROMPT);
        let rows = ledger();
        assert_eq!(rows.len(), DELEGATE_ROUNDS, "{NOT_ONCE}");
        assert!(rows.iter().all(|row| row.cwd == HOST_CWD));
        let spec = test_model().spec();
        assert!(rows.iter().all(|row| row.model == spec));

        app.queue_compact(CompactTrigger::Manual(None));
        let said = told_until(&mut world.handles, is_drained(app.run_id));
        take(&mut app, &world.handles, said);
        assert_eq!(ledger().len(), DELEGATE_ROUNDS + 1, "{NOT_ONCE}");

        app.state.session_mut().set_cwd(LOADED_PROJECT.into());
        attach_own(&mut world.handles, &mut app);
        run(&mut app, &mut world, SECOND_PROMPT);
        let rows = ledger();
        assert_eq!(rows.len(), DELEGATE_ROUNDS + 2, "{NOT_ONCE}");
        let moved = rows.iter().filter(|row| row.cwd == LOADED_PROJECT);
        assert_eq!(moved.count(), 1);
    }

    /// Whoever opens the session next finds it free, with the reply its end cut
    /// in it, also when the tab that left it closed meanwhile.
    #[test_case(false ; "the_tab_stays")]
    #[test_case(true ; "the_tab_closes")]
    fn a_session_left_is_let_go_with_its_end_on_disk(closes: bool) {
        let mut world = world([Step::stuck().streaming(FIRST_ANSWER)]);
        let mut app = test_app();
        let left = load_blank(&mut app, &mut world.handles);
        submit(&mut app, FIRST_PROMPT, Vec::new());
        let _ = world.next_request();
        assert!(world.handles.leaving(left).is_none());

        load_blank(&mut app, &mut world.handles);
        let let_go = world.handles.leaving(left).expect(NOT_LEAVING);
        let (mut other_tab, _model_slot) = stub_spawn();
        if closes {
            other_tab.take_leaving(world.handles);
        }
        runtime().block_on(let_go.cancelled());

        let reopened = OpenSession::load(left, &app.storage).expect(NOT_LET_GO);
        let messages = reopened.session.messages().iter();
        let mut said = messages.filter_map(Message::first_text_content);
        assert!(said.any(|text| text.starts_with(FIRST_ANSWER)));
    }

    /// Nobody is left to finish the session then but the tab. What was yet to be written
    /// goes to disk, and nothing holds on to the session.
    #[test]
    fn a_host_that_dies_without_a_word_leaves_the_session_to_its_tab() {
        let tmp = TempDir::new().unwrap();
        let storage = StateDir::from_path(tmp.path().to_path_buf());
        let _runtime = enter_runtime();
        let writer = Arc::new(StorageWriter::new(storage.clone(), unbounded_channel().0));
        let host_runtime = Runtime::new().unwrap();
        let on_host = host_runtime.enter();
        let deps = deps_on(HostParams::attached(storage.clone()));
        deps.host.save_through(&writer);
        let mut session = AppSession::new(&test_model().spec(), HOST_CWD);
        session.push_message(Message::user(FIRST_PROMPT.into()));
        let (session, Claimed { claim, is_on_disk }) =
            OpenSession::claimed(session, &storage).split();
        let id = session.id;
        let mut app = test_app();
        app.state.session = Arc::new(session);
        let (_teardown, stop) = CancelToken::new();
        let Attached {
            session,
            events,
            saved,
            ..
        } = deps.host.attach(AttachRequest {
            claim,
            stored: Arc::clone(&app.state.session),
            is_on_disk,
            model: test_model(),
            config: app.session_config(),
            permissions: test_permissions(),
            connector: None,
            mailbox: SessionMailbox::register(id),
            mirror: SharedMessages::default(),
            plugins: EventHandle::disconnected_for_test(),
            stop,
            cwd: PathBuf::from(HOST_CWD),
            subscriber: tui_subscriber(),
        });
        drop(on_host);
        host_runtime.shutdown_background();

        saved.rename(NAMED.into());
        let (_queue, feed, posted) = shared_queue::queue(None);
        let host = TabHost::new(saved, (feed, posted), unbounded_channel().0);
        runtime().block_on(host.serve(Arc::new(session), events));

        let stored = OpenSession::load(id, &storage).expect(NOT_LET_GO).session;
        assert_eq!(stored.title, NAMED);
        assert_eq!(stored.messages().len(), 1);
    }

    /// A build before message ids and stored owners wrote it. The names an open
    /// gives, or the result it drops that no call asked for, are no compaction,
    /// and there is no archive to get the tasks beside the chat back from.
    #[test_case(false ; "named")]
    #[test_case(true ; "named_and_repaired")]
    fn an_old_session_keeps_the_work_beside_it_as_it_opens(repaired: bool) {
        let tmp = TempDir::new().unwrap();
        let storage = StateDir::from_path(tmp.path().to_path_buf());
        let mut old = AppSession::new(&test_model().spec(), HOST_CWD);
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
        OpenSession::claimed(old, &storage).store(&storage).unwrap();

        let _runtime = enter_runtime();
        let (mut handles, _model_slot) = stub_spawn();
        let mut app = test_app();
        let open = OpenSession::load(id, &storage).unwrap();
        let history = app.apply_loaded_session(open, &test_model());
        handles.attach(history, &mut app);
        app.checkpoint();

        let session = &app.state.session;
        assert_eq!(session.messages().len(), 2);
        assert!(session.messages().iter().all(|m| m.message_id.is_some()));
        assert_eq!(whole_tasks(session), WORK_BESIDE);
    }

    /// The host starts from what the file holds, so the tab neither draws the
    /// history again nor forgets what the session cost.
    #[test]
    fn a_resumed_session_goes_on_from_its_file() {
        let _runtime = enter_runtime();
        let provider: Arc<dyn Provider> = Arc::new(Replies::of(&[LAST_ANSWER]));
        let cell = Arc::new(ArcSwap::new(slot(MODEL_A, &provider)));
        let mut session = AppSession::new(&test_model().spec(), HOST_CWD);
        session.push_message(Message::user(RESUMED_HISTORY_TEXT.into()));
        session.push_message(answer(FIRST_ANSWER).message);
        session.token_usage.input = STORED_INPUT;
        let mut app = test_app();
        let open = OpenSession::claimed(session, &StateDir::from_path(env::temp_dir()));
        let claimed = app.apply_loaded_session(open, &test_model());
        let mut handles = spawn_on(&cell, Vec::new());
        handles.attach(claimed, &mut app);

        submit(&mut app, FIRST_PROMPT, Vec::new());
        let said = told_until(&mut handles, is_drained(app.run_id));
        take(&mut app, &handles, said);

        let expected = [
            RESUMED_HISTORY_TEXT,
            FIRST_ANSWER,
            FIRST_PROMPT,
            LAST_ANSWER,
        ];
        assert_eq!(texts(&mut app), expected);
        assert_eq!(
            app.state.token_usage.input,
            STORED_INPUT + Replies::INPUT,
            "{SPEND_LOST}"
        );
    }

    /// The host holds no event back and keeps none, so each one costs the tab
    /// its stream and it takes the fold instead. What the user typed never
    /// leaves the screen meanwhile.
    #[test]
    fn a_tab_that_missed_the_log_draws_from_the_fold() {
        let _runtime = enter_runtime();
        let provider: Arc<dyn Provider> = Arc::new(Replies::of(&[FIRST_ANSWER, LAST_ANSWER]));
        let cell = Arc::new(ArcSwap::new(slot(MODEL_A, &provider)));
        let mut params = host_params();
        params.settings.feed_capacity = NO_FEED_ROOM;
        params.settings.retained_events = 0;
        let mut handles = spawn_with(&cell, Vec::new(), deps_on(params));
        let mut app = test_app();
        handles.apply_to_app(&mut app);

        let mut resyncs = 0;
        let mut notifications = RunNotificationState::default();
        for prompt in [FIRST_PROMPT, SECOND_PROMPT] {
            submit(&mut app, prompt, vec![picture()]);
            let said = told_until(&mut handles, is_drained(app.run_id));
            for update in said {
                resyncs +=
                    usize::from(matches!(&update, HostUpdate::Resync(resync) if !resync.attached));
                let _ = follow_host(&mut app, &handles.queue, &mut notifications, update);
                assert_eq!(bubbles(&mut app, prompt), [1]);
            }
            assert_eq!(app.status, Status::Idle);
            assert!(!app.is_working());
        }

        assert!(resyncs > 0, "{NEVER_FELL_BEHIND}");
        app.main_chat().flush();
        let expected = [FIRST_PROMPT, FIRST_ANSWER, SECOND_PROMPT, LAST_ANSWER];
        assert_eq!(texts(&mut app), expected);
        assert_eq!(app.state.token_usage.input, 2 * Replies::INPUT);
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
        let mut app = tab_of(&world);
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
    fn press_enter(app: &mut App, handles: &TabSession) {
        for action in app.update(Msg::Key(key(KeyCode::Enter))) {
            let Action::AnswerForm { ask, answer } = action else {
                panic!("{NOT_ANSWERED}");
            };
            handles.queue.answer_form(ask, answer);
        }
    }

    /// The run of the session waits on a login, and so does the subagent of a call it
    /// moved. The rows go below all that was said before, and one Enter is for both.
    #[test]
    fn one_enter_retries_every_parked_run() {
        let _runtime = enter_runtime();
        let provider: Arc<dyn Provider> = Arc::new(Replies {
            lapsed: AtomicBool::new(true),
            ..Replies::of(&[LAST_ANSWER])
        });
        let cell = Arc::new(ArcSwap::new(slot(MODEL_A, &provider)));
        let mut handles = spawn_on(&cell, Vec::new());
        let mut app = test_app();
        handles.apply_to_app(&mut app);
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
            stream_of(&handles).send_envelope(envelope).unwrap();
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
            stream_of(&handles).send_envelope(envelope).unwrap();
        }

        let mut requested = false;
        while !requested {
            let envelope = next_said(&mut handles);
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

        attach_own(&mut handles, &mut app);

        let mut observed = false;
        loop {
            let envelope = next_said(&mut handles);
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
        app.set_thinking(THINKING_ADAPTIVE).unwrap();

        attach_own(&mut handles, &mut app);
        let id = app.state.session.id;
        let seed = AgentSeed::live(id).expect(SEED_NOT_LIVE);
        assert_eq!(seed.chat_opts().thinking, ThinkingConfig::Adaptive);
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
    fn open_for(app: &mut App, connector: impl Connector + 'static) -> TabSession {
        let deps = AgentDeps {
            connector: Some(Arc::new(connector)),
            ..test_deps()
        };
        let claimed = app.claim_alone();
        TabSession::open(
            TabStart::of(app, claimed),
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
        let mut handles = open_for(&mut app, RefusesModelB { provider });
        let model = named_model(MODEL_A).spec();
        handles.queue.change(ConfigChange::Model { model });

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
        let mut handles = open_for(&mut app, RefusesModelB { provider });
        app.state.update_model(&named_model(MODEL_B));
        let model = SPEC_B.to_owned();
        handles.queue.change(ConfigChange::Model { model });
        push_prompt(&handles, 1, FIRST_PROMPT);

        while app.state.model.spec() != kept {
            let update = wait_next(&mut handles.host_rx, LONG_TIMEOUT).expect(MODEL_NOT_KEPT);
            if matches!(update, HostUpdate::Config { .. }) {
                handles.queue.follow_config(&mut app);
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
