//! What plugins see of a session, under every frontend. `maki.session.read`
//! answers from the runtime's own fold, each event fires its autocmds on
//! behalf of the session, and an ended session runs its `SessionEnd`
//! handlers. A frontend that runs its sessions in this process ends them for
//! plugins itself and answers their reads, see [`PluginFeed`].
//!
//! The plugin host forgets a session once its `SessionEnd` handlers ran, so
//! nothing here unregisters on drop. The read provider holds only `Arc`s of
//! plain data, so dropping it never touches the VM.

#[cfg(any(test, feature = "testing"))]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use maki_agent::headless::PromptSlots;
use maki_agent::prompt::ResolvedPrompts;
#[cfg(any(test, feature = "testing"))]
use maki_agent::{AgentEvent, SessionEvents};
use maki_agent::{AgentMode, Envelope, EventSender, RunOrigin, SessionEndReason};
use maki_lua::agent_autocmd::{self, HostEvent};
use maki_lua::session_snapshot::{HeadlessMeta, HeadlessSnapshot, MODE_BUILD, MODE_PLAN};
use maki_lua::{
    CommandCaller, EventHandle, KeybindTicket, LuaCommandInfo, MoveOutcome, RestoreItem,
};
use maki_protocol::{Ask, AskId, SessionId, SubscriptionId, ToolCallId};
use maki_providers::provider::BoxFuture;
use maki_storage::id::{MakiId, SessionRef};
use tokio::sync::mpsc::unbounded_channel;
use tokio::sync::oneshot;

/// Hops of `maki.api.run_command` behind what the user typed.
const TYPED: u8 = 0;
const ASK_PERMISSION: &str = "permission";
const ASK_QUESTION: &str = "question";
const ASK_AUTH: &str = "auth";

/// Hears all a session says, for tests that know it by that alone.
#[cfg(any(test, feature = "testing"))]
pub(crate) type Observer = Arc<dyn Fn(&Envelope) + Send + Sync>;
/// Says who hears the session of that id.
#[cfg(any(test, feature = "testing"))]
type Listen = Arc<dyn Fn(MakiId) -> Observer + Send + Sync>;

/// The plugin host of a process, shared by every session runtime it runs.
#[derive(Clone)]
pub struct LuaHost {
    handle: EventHandle,
    /// The process runs one session, so an id-less read from outside its
    /// tool calls and event handlers means it.
    sole: bool,
    /// See [`Self::overheard`].
    #[cfg(any(test, feature = "testing"))]
    listen: Option<Listen>,
}

impl LuaHost {
    /// For a process that runs one session (`maki -p`, sdk mode).
    pub fn sole(handle: EventHandle) -> Self {
        Self {
            sole: true,
            ..Self::shared(handle)
        }
    }

    /// For a process that runs many (ACP), where none is the default one.
    pub fn shared(handle: EventHandle) -> Self {
        Self {
            handle,
            sole: false,
            #[cfg(any(test, feature = "testing"))]
            listen: None,
        }
    }

    /// `listen` names an observer for each session that opens from here on. It hears all the
    /// session says, ahead of its host, and what comes too late for that.
    #[cfg(any(test, feature = "testing"))]
    pub fn overheard(
        self,
        listen: impl Fn(MakiId) -> Arc<dyn Fn(&Envelope) + Send + Sync> + Send + Sync + 'static,
    ) -> Self {
        Self {
            listen: Some(Arc::new(listen)),
            ..self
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

    /// What the user typed at the client `caller` names. The end comes the way of what the
    /// handler shows.
    pub(crate) fn run_command(&self, caller: CommandCaller, command: &LuaCommandInfo, args: &str) {
        let (plugin, name) = (Arc::clone(&command.plugin), Arc::clone(&command.name));
        self.handle
            .run_command_for(caller, plugin, name, args.to_owned(), TYPED);
    }

    /// `false` when the plugins are gone, and nobody runs the handler.
    pub(crate) fn press(&self, ticket: KeybindTicket) -> bool {
        self.handle.run_keybind_callback(ticket)
    }

    /// A queued request, so its handlers may run after those of a key pressed later.
    pub(crate) fn fire(&self, chat: MakiId, event: HostEvent<'_>) {
        self.handle.fire(Some(&chat), event);
    }

    /// What plugins read as the size of the terminal, `None` once `client` is gone.
    pub(crate) fn set_screen(&self, client: &SubscriptionId, size: Option<(u16, u16)>) {
        let client = Arc::from(client.0.as_str());
        self.handle.set_client_screen(client, size);
    }

    /// Has the plugin of a call that the host ran itself draw its row, as it does for a
    /// call of a stored session. Returns once `events` has all of it, and at once when no
    /// plugin has such a tool.
    pub(crate) async fn draw(&self, call: RestoreItem, events: &EventSender) {
        let (reply, mut drawn) = unbounded_channel();
        let reply = EventSender::new(reply, events.run_id());
        self.handle.request_restore(call, reply);
        while let Some(envelope) = drawn.recv().await {
            let _ = events.send_envelope(envelope);
        }
    }

    /// Has the plugin of a finished call draw its row again. What it draws comes on `events`,
    /// and nothing does for a tool no plugin draws.
    pub(crate) fn restore(&self, call: RestoreItem, events: EventSender) {
        self.handle.request_restore(call, events);
    }

    /// The user clicked line `row` of what a call of `chat` drew. A running one changes its live
    /// body. What the click makes of any other comes on `events`, drawn anew from `finished` if
    /// the plugin let go of it.
    pub(crate) fn click(
        &self,
        chat: MakiId,
        call: &ToolCallId,
        row: usize,
        events: EventSender,
        finished: Option<RestoreItem>,
    ) {
        let call = call.0.clone();
        let handle = &self.handle;
        handle.request_answered_click(chat, call, row, events, finished);
    }

    /// An install is a queued request, so this never waits on the Lua thread.
    pub(crate) fn open(
        &self,
        id: SessionRef,
        cwd: String,
        model: String,
        mode: &AgentMode,
    ) -> LuaSession {
        let snapshot = HeadlessSnapshot::default();
        let planning = Arc::new(AtomicBool::new(plans(mode)));
        let session = LuaSession {
            handle: self.handle.clone(),
            id: id.clone(),
            snapshot: Some(snapshot.clone()),
            planning: Arc::clone(&planning),
            #[cfg(any(test, feature = "testing"))]
            observer: self.listen.as_ref().map(|listen| listen(id.id())),
        };
        snapshot.install(
            &self.handle,
            HeadlessMeta {
                id,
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

fn plans(mode: &AgentMode) -> bool {
    matches!(mode, AgentMode::Plan(_))
}

/// One session's place on the [`LuaHost`], owned by its runtime. The event
/// reader holds a clone.
#[derive(Clone)]
pub(crate) struct LuaSession {
    handle: EventHandle,
    id: SessionRef,
    /// `None` when a frontend answers `maki.session.read` for the session.
    snapshot: Option<HeadlessSnapshot>,
    planning: Arc<AtomicBool>,
    #[cfg(any(test, feature = "testing"))]
    observer: Option<Observer>,
}

impl LuaSession {
    /// A session whose frontend answers what plugins read of it.
    pub(crate) fn of_a_frontend(handle: EventHandle, id: SessionRef) -> Self {
        Self {
            handle,
            id,
            snapshot: None,
            planning: Arc::default(),
            #[cfg(any(test, feature = "testing"))]
            observer: None,
        }
    }

    /// Folded in before the dispatch, so a plugin handling `TurnEnd` finds
    /// the finished totals when it calls `maki.session.read()`.
    pub(crate) fn observe(&self, envelope: &Envelope, origin: Option<&RunOrigin>) {
        if let Some(snapshot) = &self.snapshot {
            snapshot.observe(envelope);
        }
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

/// How plugins hear of a session: the one reader of its events tells them of each.
/// A frontend in this process holds on to it, since plugins are ahead of what it was
/// told, and it ends the session for them.
#[derive(Clone, Default)]
pub struct PluginFeed(Arc<Feed>);

#[derive(Default)]
struct Feed {
    listening: Mutex<Option<LuaSession>>,
    runs_ended: AtomicUsize,
    #[cfg(any(test, feature = "testing"))]
    observer: OnceLock<Observer>,
}

impl PluginFeed {
    pub(crate) fn to(session: Option<LuaSession>) -> Self {
        #[cfg(any(test, feature = "testing"))]
        let observer = session
            .as_ref()
            .and_then(|session| session.observer.clone());
        Self(Arc::new(Feed {
            listening: Mutex::new(session),
            #[cfg(any(test, feature = "testing"))]
            observer: observer.map_or_else(OnceLock::new, OnceLock::from),
            ..Feed::default()
        }))
    }

    /// `ends_run` says that a root run of the session ends with `envelope`. That counts
    /// ahead of the fire, so whoever answers a handler knows of the end.
    pub(crate) fn hear(&self, envelope: &Envelope, origin: Option<&RunOrigin>, ends_run: bool) {
        if ends_run {
            self.0.runs_ended.fetch_add(1, Ordering::Relaxed);
        }
        let listening = self.0.listening.lock();
        let listening = listening.unwrap_or_else(PoisonError::into_inner);
        if let Some(session) = &*listening {
            session.observe(envelope, origin);
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn observe(&self, observer: Observer) {
        let _ = self.0.observer.set(observer);
    }

    /// Apart from [`Self::hear`], so what goes wrong there is not what the observer hears.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn tell_observer(&self, envelope: &Envelope) {
        if let Some(observer) = self.0.observer.get() {
            observer(envelope);
        }
    }

    /// The observer also hears that `events` ended, and what comes too late for
    /// everybody else.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) fn hear_late(&self, mut events: SessionEvents) {
        let Some(observer) = self.0.observer.get().cloned() else {
            return;
        };
        observer(&Envelope {
            event: AgentEvent::StreamClosed,
            subagent: None,
            run_id: 0,
        });
        tokio::spawn(async move {
            while let Some(envelope) = events.late_for_test().await {
                observer(&envelope);
            }
        });
    }

    /// How many root runs ended by what plugins heard. A failure outside any run
    /// counts as none, since the session's log need not tell of it.
    pub fn runs_ended(&self) -> usize {
        self.0.runs_ended.load(Ordering::Relaxed)
    }

    /// Nothing of the session fires once this returns. For right before its
    /// `SessionEnd`, as its agent takes a while to stop.
    pub fn silence(&self) {
        let listening = self.0.listening.lock();
        *listening.unwrap_or_else(PoisonError::into_inner) = None;
    }
}
