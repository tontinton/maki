//! What plugins see of a session, under every frontend. `maki.session.read`
//! answers from the runtime's own fold, each event fires its autocmds on
//! behalf of the session, and an ended session runs its `SessionEnd`
//! handlers.
//!
//! The plugin host forgets a session once its `SessionEnd` handlers ran, so
//! nothing here unregisters on drop. The read provider holds only `Arc`s of
//! plain data, so dropping it never touches the VM.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use maki_agent::headless::PromptSlots;
use maki_agent::prompt::ResolvedPrompts;
use maki_agent::{AgentMode, Envelope, RunOrigin, SessionEndReason};
use maki_lua::agent_autocmd::{self, HostEvent};
use maki_lua::session_snapshot::{HeadlessMeta, HeadlessSnapshot, MODE_BUILD, MODE_PLAN};
use maki_lua::{EventHandle, MoveOutcome};
use maki_protocol::{Ask, AskId, SessionId, SubscriptionId, ToolCallId, UiEvent};
use maki_providers::provider::BoxFuture;
use maki_storage::id::{MakiId, SessionRef};
use tokio::sync::oneshot;

use crate::host::UiEvents;

const ASK_PERMISSION: &str = "permission";
const ASK_QUESTION: &str = "question";
const ASK_AUTH: &str = "auth";
const ASK_TRUST: &str = "trust";
const ASK_PLUGIN: &str = "plugin";
const ASK_UNKNOWN: &str = "unknown";

/// The plugin host of a process, shared by every session runtime it runs.
#[derive(Clone)]
pub struct LuaHost {
    handle: EventHandle,
    /// The process runs one session, so an id-less read from outside its
    /// tool calls and event handlers means it.
    sole: bool,
}

impl LuaHost {
    /// For a process that runs one session (`maki -p`, sdk mode).
    pub fn sole(handle: EventHandle) -> Self {
        Self { handle, sole: true }
    }

    /// For a process that runs many (ACP), where none is the default one.
    pub fn shared(handle: EventHandle) -> Self {
        Self {
            handle,
            sole: false,
        }
    }

    /// `AskPending`: `ask` waits and no attached client answers it, so a
    /// notifier can reach the user elsewhere (decision 7). A queued request,
    /// like every fire.
    pub(crate) fn ask_pending(
        &self,
        session: &SessionId,
        id: &AskId,
        ask: &Ask,
        title: Option<&str>,
    ) {
        let (kind, tool) = match ask {
            Ask::Permission(permission) => (ASK_PERMISSION, Some(permission.tool.as_str())),
            Ask::Question { .. } => (ASK_QUESTION, None),
            Ask::Auth { .. } => (ASK_AUTH, None),
            Ask::Trust { .. } => (ASK_TRUST, None),
            Ask::Plugin { .. } => (ASK_PLUGIN, None),
            Ask::Unknown(_) => (ASK_UNKNOWN, None),
        };
        self.handle.fire(
            Some(session),
            HostEvent::AskPending {
                id: &id.0,
                kind,
                tool,
                title,
            },
        );
    }

    /// Asks `call` of `chat` to move to the background, as Ctrl+B does. It
    /// answers once the hook of its plugin ran.
    pub(crate) fn move_call(
        &self,
        chat: MakiId,
        call: &ToolCallId,
    ) -> oneshot::Receiver<MoveOutcome> {
        self.handle.request_background_in(chat, call.0.clone())
    }

    /// The user stops what `chat` runs in the background under `call`. Answers
    /// the plugin it was of, `None` when nothing runs there or it was stopped
    /// before.
    pub(crate) fn stop_task(&self, chat: MakiId, call: &ToolCallId) -> Option<Arc<str>> {
        self.handle.stop_task(chat, &call.0)
    }

    /// For after the stop, so a handler finds the task gone.
    pub(crate) fn task_stopped(
        &self,
        session: &SessionId,
        call: &ToolCallId,
        plugin: Option<&str>,
    ) {
        let stopped = HostEvent::TaskStopped {
            id: &call.0,
            plugin,
        };
        self.handle.fire(Some(session), stopped);
    }

    /// An install is a queued request, so this never waits on the Lua thread.
    pub(crate) fn open(
        &self,
        id: SessionRef,
        cwd: String,
        model: String,
        mode: &AgentMode,
    ) -> LuaSession {
        let session = LuaSession {
            handle: self.handle.clone(),
            id,
            snapshot: HeadlessSnapshot::default(),
            planning: Arc::new(AtomicBool::new(plans(mode))),
        };
        let planning = Arc::clone(&session.planning);
        session.snapshot.install(
            &self.handle,
            HeadlessMeta {
                id: session.id.clone(),
                cwd,
                model,
                focused: self.sole,
            },
            move || {
                if planning.load(Ordering::Relaxed) {
                    MODE_PLAN
                } else {
                    MODE_BUILD
                }
            },
        );
        session
    }
}

/// Taken off the Lua thread, as a key sent straight into a window is.
impl UiEvents for LuaHost {
    fn event(&self, from: Option<&SubscriptionId>, event: UiEvent) {
        self.handle.ui_event(from, event);
    }
}

fn plans(mode: &AgentMode) -> bool {
    matches!(mode, AgentMode::Plan(_))
}

/// One session's place on the [`LuaHost`], owned by its runtime. The event
/// reader holds a clone.
#[derive(Clone)]
pub(crate) struct LuaSession {
    handle: EventHandle,
    id: SessionRef,
    snapshot: HeadlessSnapshot,
    planning: Arc<AtomicBool>,
}

impl LuaSession {
    /// Folded in before the dispatch, so a plugin handling `TurnEnd` finds
    /// the finished totals when it calls `maki.session.read()`.
    pub(crate) fn observe(&self, envelope: &Envelope, origin: Option<&RunOrigin>) {
        self.snapshot.observe(envelope);
        agent_autocmd::dispatch(&self.handle, &self.id, envelope, origin);
    }

    /// Plugins answer for this session, the way the TUI asks for its own.
    pub(crate) fn prompt_slots(&self) -> PromptSlots {
        let (handle, id) = (self.handle.clone(), self.id.clone());
        Arc::new(move || -> BoxFuture<'static, ResolvedPrompts> {
            let (handle, id) = (handle.clone(), id.clone());
            Box::pin(async move { handle.collect_prompt_slots(Some(id.as_str())).await })
        })
    }

    pub(crate) fn switch_mode(&self, mode: &AgentMode) {
        self.planning.store(plans(mode), Ordering::Relaxed);
    }

    /// Returns once the handlers of every event fired so far ran.
    pub(crate) async fn dispatched(&self) {
        self.handle.dispatched().await;
    }

    /// Returns once the `SessionEnd` handlers ran and the session's jobs were
    /// reaped, or the teardown deadline passed.
    pub(crate) async fn end(&self, reason: SessionEndReason) {
        self.handle.end_sessions([self.id.id()], reason).await;
    }
}
