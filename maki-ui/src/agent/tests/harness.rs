//! A tab on a session of a real host, under a scripted model and a real plugin host.
//! Scenarios follow a prompt from the queue to what the model reads, what the tab is told
//! and what the session file keeps.

use std::collections::{HashMap, VecDeque};
use std::future::pending;
use std::path::Path;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use crossterm::event::KeyCode;
use maki_agent::channel::try_recv;
use maki_agent::headless::Connector;
use maki_agent::tools::ToolRegistry;
use maki_agent::{
    AgentEvent, AgentSeed, DoneReason, Envelope, EventSender, RunOrigin, SessionEndReason,
    SessionMailbox,
};
use maki_config::PluginsConfig;
use maki_lua::test_support::{runtime, wait_next};
use maki_lua::{EventHandle, PluginHost, UiAction};
use maki_protocol::{OpenSession, SameProcess, SessionApi, SessionId, SessionView};
use maki_providers::provider::{BoxFuture, Provider};
use maki_providers::{
    AgentError, ContentBlock, Message, Model, ModelInfo, ProviderEvent, RequestOptions, Role,
    StopReason, StreamResponse, Timeouts, TokenUsage,
};
use maki_server::testing::ScriptedStack;
use maki_server::{HostParams, HostSettings, LocalHost, LuaHost};
use maki_storage::StateDir;
use maki_storage::id::{MakiId, SessionRef};
use serde_json::Value;
use tempfile::TempDir;
use tokio::runtime::EnterGuard;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::yield_now;
use tokio::time::timeout;

use crate::AppSession;
use crate::agent::model::new_session;
use crate::agent::shared_queue::{QueuedInput, Work};
use crate::agent::{HostUpdate, QueuedMessage, RemoteTab};
use crate::app::tests::{enter_runtime, own_client, test_writer};
use crate::app::{App, Msg};
use crate::components::key;

/// Only a hang reaches it. A Mac of the CI that runs the hunts beside this has taken over 30 s
/// for what takes one.
pub(super) const WAIT: Duration = Duration::from_secs(120);
pub(super) const GATE_CLOSED: &str = "the scripted model stopped waiting for its release";
const SCRIPT_EXHAUSTED: &str = "the model was asked for more turns than the test scripted";
const SCRIPTED_PROVIDER: &str = "scripted-provider";
const HOST_STARTS: &str = "the plugin host starts";
const PLUGINS_LOAD: &str = "the bundled plugins and the test tools load";
const STATE_DIR: &str = "a temporary state dir for the session files";
const NO_REQUEST: &str = "the model was never asked";
const NO_EVENT: &str = "the agent never reported the event the test waits for";
const SERIALIZES: &str = "messages serialize";
const NOT_IDLE: &str = "check for extra requests only once the loop reported it is idle";
const EXTRA_REQUEST: &str = "an extra request went out";
const LOOP_KEPT_RUNNING: &str = "the session outlived its host";
const NOT_OPENED: &str = "the host opens the session, and a tab on it";
const NOT_LIVE: &str = "the session of the tab is live";
const HOST_SILENT: &str = "the host never told that nothing is left to run";
const NOT_SAVED: &str = "the session file does not load";
const NOTHING_SAVED: &str = "the session file kept no transcript";
const TRANSCRIPT_DIFFERS: &str = "the session file does not keep what the model read";
const GAUGE_DIFFERS: &str = "the session file does not keep the context size of the last run";
pub(super) const CWD: &str = "/tmp";
/// What each scripted answer reports reading, so the context size in the file is not a
/// default zero.
const CONTEXT_TOKENS: u64 = 1_000;

/// Test tools and the bundled ones register in the process-wide registry the
/// agent loop reads, so two hosts must not overlap in one process.
static SERIAL: Mutex<()> = Mutex::new(());

fn serialized(messages: &[Message]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| serde_json::to_value(message).expect(SERIALIZES))
        .collect()
}

pub(super) struct SeenRequest {
    system: String,
    tools: Value,
    pub(super) messages: Vec<Message>,
}

impl SeenRequest {
    fn serialized(&self) -> Vec<Value> {
        serialized(&self.messages)
    }

    pub(super) fn observations(&self) -> Vec<&Message> {
        self.messages
            .iter()
            .filter(|message| message.is_observation())
            .collect()
    }

    pub(super) fn tool_result(&self, id: &str) -> Option<(&str, bool)> {
        self.messages
            .iter()
            .flat_map(|message| &message.content)
            .find_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } if tool_use_id == id => Some((content.as_str(), *is_error)),
                _ => None,
            })
    }

    /// What the user said, in order, as the bubbles show it.
    pub(super) fn prompts(&self) -> Vec<&str> {
        self.messages
            .iter()
            .filter(|message| message.role == Role::User && !message.is_from_host())
            .filter_map(Message::user_text)
            .collect()
    }
}

/// The contract that keeps the cache and every thinking block valid.
#[track_caller]
pub(super) fn assert_append_only(prev: &SeenRequest, next: &SeenRequest) {
    assert_eq!(prev.system, next.system, "system changed");
    let (prev_tools, next_tools) = (
        prev.tools.as_array().expect("tools are a list"),
        next.tools.as_array().expect("tools are a list"),
    );
    assert!(next_tools.starts_with(prev_tools), "tools were edited");
    assert!(
        next.serialized().starts_with(&prev.serialized()),
        "earlier messages were edited"
    );
}

pub(super) struct Step {
    response: StreamResponse,
    streamed: Option<String>,
    hold: Option<UnboundedReceiver<()>>,
}

impl Step {
    pub(super) fn new(response: StreamResponse) -> Self {
        Self {
            response,
            streamed: None,
            hold: None,
        }
    }

    /// The model answers once the test sends on the paired sender, and never
    /// if the sender is gone.
    pub(super) fn held(mut self, hold: UnboundedReceiver<()>) -> Self {
        self.hold = Some(hold);
        self
    }

    /// The model never answers, so only a cancel ends the turn.
    pub(super) fn stuck() -> Self {
        Self::new(StreamResponse::default()).held(unbounded_channel::<()>().1)
    }

    /// {text} reaches the screen as soon as the model is asked, the way a
    /// reply shows while the model still writes it.
    pub(super) fn streaming(mut self, text: &str) -> Self {
        self.streamed = Some(text.to_owned());
        self
    }
}

fn response(content: Vec<ContentBlock>, stop_reason: StopReason) -> StreamResponse {
    StreamResponse {
        message: Message {
            role: Role::Assistant,
            content,
            ..Default::default()
        },
        usage: TokenUsage {
            input: CONTEXT_TOKENS,
            ..TokenUsage::default()
        },
        stop_reason: Some(stop_reason),
        ..Default::default()
    }
}

pub(super) fn answer(text: &str) -> StreamResponse {
    response(
        vec![ContentBlock::Text { text: text.into() }],
        StopReason::EndTurn,
    )
}

pub(super) fn call(id: &str, tool: &str, input: Value) -> StreamResponse {
    response(
        vec![ContentBlock::tool_use(id, tool, input)],
        StopReason::ToolUse,
    )
}

struct ScriptedProvider {
    steps: Mutex<VecDeque<Step>>,
    requests: Sender<SeenRequest>,
}

impl Provider for ScriptedProvider {
    fn stream_message<'a>(
        &'a self,
        _model: &'a Model,
        messages: &'a [Message],
        system: &'a str,
        tools: &'a Value,
        event_tx: &'a UnboundedSender<ProviderEvent>,
        _opts: RequestOptions,
        _session_id: Option<&'a SessionRef>,
    ) -> BoxFuture<'a, Result<StreamResponse, AgentError>> {
        let _ = self.requests.send(SeenRequest {
            system: system.to_owned(),
            tools: tools.clone(),
            messages: messages.to_vec(),
        });
        let step = self
            .steps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        if let Some(text) = step.as_ref().and_then(|step| step.streamed.clone()) {
            let _ = event_tx.send(ProviderEvent::TextDelta { text });
        }
        Box::pin(async move {
            let Some(step) = step else {
                return Err(AgentError::Tool {
                    tool: SCRIPTED_PROVIDER.into(),
                    message: SCRIPT_EXHAUSTED.into(),
                });
            };
            if let Some(mut hold) = step.hold
                && hold.recv().await.is_none()
            {
                pending::<()>().await;
            }
            Ok(step.response)
        })
    }

    fn list_models(&self) -> BoxFuture<'_, Result<Vec<ModelInfo>, AgentError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// What a scenario keeps of an event.
#[derive(Debug)]
pub(super) enum Fact {
    RunStarted(RunOrigin),
    QueueItemConsumed(String),
    ToolDone {
        id: String,
        backgrounded: bool,
    },
    ObservationLine {
        text: String,
        detail: Option<String>,
    },
    Done {
        reason: DoneReason,
        context_size: u32,
    },
    Error(String),
    QueueDrained,
    Other,
}

impl From<&AgentEvent> for Fact {
    fn from(event: &AgentEvent) -> Self {
        match event {
            AgentEvent::RunStarted { origin } => Self::RunStarted(origin.clone()),
            AgentEvent::QueueItemConsumed { text, .. } => Self::QueueItemConsumed(text.clone()),
            AgentEvent::ToolDone(done) => Self::ToolDone {
                id: done.id.clone(),
                backgrounded: done.backgrounded,
            },
            AgentEvent::ObservationLine { text, detail, .. } => Self::ObservationLine {
                text: text.clone(),
                detail: detail.clone(),
            },
            AgentEvent::Done {
                reason,
                context_size,
                ..
            } => Self::Done {
                reason: *reason,
                context_size: *context_size,
            },
            AgentEvent::Error { message, .. } => Self::Error(message.clone()),
            AgentEvent::QueueDrained => Self::QueueDrained,
            _ => Self::Other,
        }
    }
}

/// Connects every model to the one provider.
struct Gives(Arc<dyn Provider>);

impl Connector for Gives {
    fn connect<'a>(
        &'a self,
        _model: &'a mut Model,
        _timeouts: Timeouts,
    ) -> BoxFuture<'a, Result<Arc<dyn Provider>, AgentError>> {
        Box::pin(async { Ok(Arc::clone(&self.0)) })
    }
}

/// A tab on a session of a host in this process, both as the event loop has them.
pub(super) struct Hosted {
    pub(super) host: Arc<LocalHost>,
    pub(super) tab: RemoteTab,
    /// What the agents of the host say, ahead of what it makes of it. Only the first tab of a
    /// host hears that.
    pub(super) said: UnboundedReceiver<Envelope>,
    /// The session as the host had it as the tab opened.
    view: SessionView,
    state: Arc<TempDir>,
}

impl Hosted {
    /// A new session on a host of its own, which answers by `provider` and runs the plugins
    /// behind `plugins`.
    pub(super) fn on(
        provider: Arc<dyn Provider>,
        plugins: EventHandle,
        settings: HostSettings,
    ) -> Self {
        let state = Arc::new(TempDir::new().expect(STATE_DIR));
        let registry = Arc::clone(ToolRegistry::global_arc());
        let stack = ScriptedStack::with_registry(Gives(provider), registry);
        let (tell, said) = unbounded_channel();
        let lua = LuaHost::shared(plugins).overheard(move |_| {
            let tell = tell.clone();
            Arc::new(move |envelope: &Envelope| {
                let _ = tell.send(envelope.clone());
            })
        });
        let host = LocalHost::new(HostParams {
            is_tui: true,
            lua: Some(lua),
            settings: HostSettings {
                custom_commands: false,
                earlier_bytes: None,
                ..settings
            },
            ..HostParams::new(Arc::new(stack), storage_in(&state))
        });
        Self::open(Arc::new(host), state, new_session(None, CWD.into()), said)
    }

    fn open(
        host: Arc<LocalHost>,
        state: Arc<TempDir>,
        request: OpenSession,
        said: UnboundedReceiver<Envelope>,
    ) -> Self {
        let opens = async {
            let info = host.open(request).await?;
            let api = Arc::clone(&host) as Arc<dyn SessionApi>;
            RemoteTab::open(api, Arc::new(SameProcess), info.id, info.cwd).await
        };
        let (tab, view) = runtime().block_on(opens).expect(NOT_OPENED);
        Self {
            host,
            tab,
            said,
            view,
            state,
        }
    }

    /// Another tab on the same host.
    pub(super) fn beside(&self, request: OpenSession) -> Self {
        let (host, state) = (Arc::clone(&self.host), Arc::clone(&self.state));
        Self::open(host, state, request, unbounded_channel().1)
    }

    pub(super) fn id(&self) -> SessionId {
        SessionId(self.tab.session().to_string())
    }

    pub(super) fn storage(&self) -> StateDir {
        storage_in(&self.state)
    }

    /// The app of the tab as it opens.
    pub(super) fn app(&self) -> App {
        let writer = Arc::new(test_writer(self.storage()));
        let client = own_client(self.storage(), writer, EventHandle::disconnected_for_test());
        self.tab.app(Path::new(CWD), self.view.clone(), client)
    }

    pub(super) fn mailbox(&self) -> SessionMailbox {
        SessionMailbox::open(self.tab.session()).expect(NOT_LIVE)
    }

    /// What the agent of the session gives to others that start from it. It comes up behind
    /// the session.
    pub(super) fn seed(&self) -> Arc<AgentSeed> {
        let lives = async {
            loop {
                if let Some(seed) = AgentSeed::live(self.tab.session()) {
                    return seed;
                }
                yield_now().await;
            }
        };
        runtime()
            .block_on(async { timeout(WAIT, lives).await })
            .expect(NOT_LIVE)
    }

    /// Where the agent of the session speaks, as Lua keeps it.
    pub(super) fn stream(&self) -> EventSender {
        self.seed().events.clone()
    }

    /// The host answered all that the tab sent so far. Only then can the run in flight take a
    /// prompt typed behind it.
    pub(super) fn until_heard(&self) {
        runtime().block_on(self.tab.until_heard());
    }

    /// The host ends as the process does, and the session is on disk.
    #[track_caller]
    pub(super) fn shut_down(&self) -> AppSession {
        self.until_heard();
        let ends = self.host.shutdown(SessionEndReason::Shutdown, WAIT);
        assert!(runtime().block_on(ends).all_ended, "{LOOP_KEPT_RUNNING}");
        AppSession::load(self.tab.session(), &self.storage()).expect(NOT_SAVED)
    }
}

fn storage_in(state: &TempDir) -> StateDir {
    StateDir::from_path(state.path().to_path_buf())
}

pub(super) struct World {
    pub(super) handles: Hosted,
    pub(super) host: PluginHost,
    pub(super) ui: UnboundedReceiver<UiAction>,
    requests: Receiver<SeenRequest>,
    facts: Vec<Fact>,
    _serial: MutexGuard<'static, ()>,
    _runtime: EnterGuard<'static>,
}

impl World {
    /// A new tab on a host with the bundled plugins and the test's own {plugin} loaded,
    /// answering with {steps} in order.
    pub(super) fn start(plugin: &str, source: &str, steps: Vec<Step>) -> Self {
        let serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let entered = enter_runtime();
        let mut host = PluginHost::new(Arc::clone(ToolRegistry::global_arc())).expect(HOST_STARTS);
        host.load_builtins(&PluginsConfig::from_plugins(HashMap::new()))
            .and_then(|()| host.load_source(plugin, source))
            .expect(PLUGINS_LOAD);
        let ui = host.take_ui_action_rx().unwrap();
        let (seen_requests, requests) = channel();
        let provider = Arc::new(ScriptedProvider {
            steps: Mutex::new(steps.into()),
            requests: seen_requests,
        });
        Self {
            handles: Hosted::on(provider, host.event_handle(), HostSettings::default()),
            host,
            ui,
            requests,
            facts: Vec::new(),
            _serial: serial,
            _runtime: entered,
        }
    }

    pub(super) fn chat(&self) -> MakiId {
        self.handles.tab.session()
    }

    /// A prompt the tab sends as its run {run_id}, which the host has by the time this
    /// returns. Behind a run in flight it waits.
    pub(super) fn prompt(&mut self, run_id: u64, text: &str) {
        self.handles.tab.queue.push(QueuedInput {
            work: Work::Prompt(QueuedMessage {
                text: text.to_owned(),
                images: Vec::new(),
            }),
            run_id,
            displayed: true,
        });
        self.handles.until_heard();
    }

    /// Text typed into the tab's input box and left there unsent.
    pub(super) fn type_draft(&self, text: &str) {
        let mut app = self.handles.app();
        for typed in text.chars() {
            app.update(Msg::Key(key(KeyCode::Char(typed))));
        }
        app.sync_host_now();
    }

    /// Esc on {run_id}. It lands before this returns, like the event loop does it.
    pub(super) fn cancel(&self, run_id: u64) {
        self.handles.tab.queue.cancel_through(run_id);
        self.handles.until_heard();
    }

    fn hear(&mut self, envelope: &Envelope) {
        self.facts.push(Fact::from(&envelope.event));
    }

    #[track_caller]
    pub(super) fn wait_for(&mut self, is_wanted: impl Fn(&AgentEvent) -> bool) {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let envelope = wait_next(&mut self.handles.said, left).expect(NO_EVENT);
            self.hear(&envelope);
            if is_wanted(&envelope.event) {
                return;
            }
        }
    }

    /// The host told the tab that nothing is left to run. All its agents said by then was
    /// heard ahead of that.
    #[track_caller]
    pub(super) fn wait_idle(&mut self) {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let update = wait_next(&mut self.handles.tab.host_rx, left).expect(HOST_SILENT);
            if matches!(update, HostUpdate::Drained { .. }) {
                break;
            }
        }
        while let Ok(envelope) = try_recv(&mut self.handles.said) {
            self.hear(&envelope);
        }
        self.facts.push(Fact::QueueDrained);
    }

    /// The handler of the call {id} runs and the call can move.
    #[track_caller]
    pub(super) fn wait_movable(&mut self, id: &str) {
        self.wait_for(
            |event| matches!(event, AgentEvent::ToolMovable { id: movable, movable: true } if movable == id),
        );
    }

    #[track_caller]
    pub(super) fn next_request(&self) -> SeenRequest {
        self.requests.recv_timeout(WAIT).expect(NO_REQUEST)
    }

    /// The session is idle, without errors, and asked the model nothing the test did not
    /// take. The provider records a request before it answers and the host tells of the end
    /// after the last answer, so `try_recv` is exact here.
    #[track_caller]
    pub(super) fn assert_settled(&self) {
        assert!(
            matches!(self.facts.last(), Some(Fact::QueueDrained)),
            "{NOT_IDLE}"
        );
        assert!(self.requests.try_recv().is_err(), "{EXTRA_REQUEST}");
        let errors = self.facts.iter().filter_map(|fact| match fact {
            Fact::Error(message) => Some(message.as_str()),
            _ => None,
        });
        let errors: Vec<&str> = errors.collect();
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// Every event heard so far, in order.
    pub(super) fn facts(&self) -> impl Iterator<Item = &Fact> {
        self.facts.iter()
    }

    /// The prompt each run started with, the last of those it took.
    pub(super) fn started_with(&self) -> Vec<&str> {
        let started = self.facts().filter_map(|fact| match fact {
            Fact::RunStarted(RunOrigin::Prompt { text, .. }) => Some(text.as_str()),
            _ => None,
        });
        started.collect()
    }

    /// The queued messages a run took.
    pub(super) fn consumed(&self) -> Vec<&str> {
        let consumed = self.facts().filter_map(|fact| match fact {
            Fact::QueueItemConsumed(text) => Some(text.as_str()),
            _ => None,
        });
        consumed.collect()
    }

    /// How every run ended.
    pub(super) fn done_reasons(&self) -> Vec<DoneReason> {
        let done = self.facts().filter_map(|fact| match fact {
            Fact::Done { reason, .. } => Some(*reason),
            _ => None,
        });
        done.collect()
    }

    /// Ends the host the way a quit does, then reads the session file back.
    #[track_caller]
    pub(super) fn quit(self) -> Quit {
        let measured = self.facts().filter_map(|fact| match fact {
            Fact::Done { context_size, .. } => Some(*context_size),
            _ => None,
        });
        Quit {
            context_size: measured.last(),
            saved: self.handles.shut_down(),
            untaken_requests: self.requests.try_iter().count(),
        }
    }
}

/// What quitting leaves behind.
pub(super) struct Quit {
    /// The session file, read back the way a resume reads it.
    pub(super) saved: AppSession,
    /// Requests the model got that the scenario never took. The session is over, so the count
    /// is final.
    pub(super) untaken_requests: usize,
    context_size: Option<u32>,
}

impl Quit {
    /// The file keeps exactly what the model read in {last}, then its
    /// {reply}, and the context size of the last run.
    #[track_caller]
    pub(super) fn assert_saved(&self, last: &SeenRequest, reply: &str) {
        let (answered, read) = self.saved.messages().split_last().expect(NOTHING_SAVED);
        assert_eq!(serialized(read), last.serialized(), "{TRANSCRIPT_DIFFERS}");
        assert_eq!(answered.role, Role::Assistant);
        assert_eq!(answered.first_text_content(), Some(reply));
        assert_eq!(
            Some(self.saved.meta.context_size),
            self.context_size,
            "{GAUGE_DIFFERS}"
        );
    }
}
