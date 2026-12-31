//! A real agent loop under a scripted model and a real plugin host, serving
//! a real tab that saves to disk. Scenarios follow a prompt from the queue to
//! what the model reads, what the tab shows and what the session file keeps.

use std::collections::{HashMap, VecDeque};
use std::future::pending;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use arc_swap::{ArcSwap, ArcSwapOption};
use crossterm::event::KeyCode;
use maki_agent::permissions::PermissionManager;
use maki_agent::tools::ToolRegistry;
use maki_agent::{
    AgentConfig, AgentEvent, DoneReason, Envelope, ModelSlot, RunOrigin, ToolOutputLines,
};
use maki_config::project::{self, TrustMode};
use maki_config::{PermissionsConfig, PluginsConfig, UiConfig};
use maki_lua::test_support::{runtime, wait_next};
use maki_lua::{
    HintReader, InputRulesReader, KeymapReader, LuaCommandReader, PluginHost, UiAction,
};
use maki_providers::provider::{BoxFuture, Provider};
use maki_providers::{
    AgentError, ContentBlock, Message, Model, ModelInfo, ProviderEvent, RequestOptions, Role,
    StopReason, StreamResponse, TokenUsage,
};
use maki_storage::StateDir;
use maki_storage::id::{MakiId, SessionRef};
use serde_json::Value;
use tempfile::TempDir;
use tokio::runtime::EnterGuard;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::timeout;

use crate::agent::shared_queue::{QueuedInput, Work};
use crate::agent::{AgentHandles, QueuedMessage, Respawn};
use crate::app::tests::enter_runtime;
use crate::app::{App, Msg};
use crate::components::{key, test_model};
use crate::storage_writer::StorageWriter;
use crate::{AppSession, OpenSession};

use super::{test_deps, until_host_read};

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
const ABANDONED_RUN_SHOWN: &str =
    "the tab showed an event of a run it stopped following before any later run started";
const LOOP_KEPT_RUNNING: &str = "the agent loop outlived its teardown";
const LOOP_FAILED: &str = "the agent loop panicked";
const WRITER_SHARED: &str = "the closed tab must hold the only other writer reference";
const UNSAVED: &str = "a session write never landed";
const NOT_SAVED: &str = "the session file does not load";
const NOTHING_SAVED: &str = "the session file kept no transcript";
const TRANSCRIPT_DIFFERS: &str = "the session file does not keep what the model read";
const GAUGE_DIFFERS: &str = "the session file does not keep the context size the tab showed last";
const CWD: &str = "/tmp";
const INPUT_HISTORY_SIZE: usize = 100;
/// What each scripted answer reports reading, so the context size the tab
/// shows and saves is not a default zero.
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

/// What a scenario keeps of an event the tab heard, since the tab takes the
/// event itself.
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

#[derive(Debug)]
struct Heard {
    /// The tab only shows main chat events of the run it follows.
    shown: bool,
    fact: Fact,
}

fn reasons_of<'a>(facts: impl Iterator<Item = &'a Fact>) -> Vec<DoneReason> {
    facts
        .filter_map(|fact| match fact {
            Fact::Done { reason, .. } => Some(*reason),
            _ => None,
        })
        .collect()
}

pub(super) struct World {
    pub(super) handles: AgentHandles,
    pub(super) host: PluginHost,
    pub(super) ui: UnboundedReceiver<UiAction>,
    /// The tab the loop serves. It hears every event, and its host stores them. Its run
    /// id is the run it follows.
    tab: App,
    model_slot: Arc<ArcSwap<ModelSlot>>,
    writer: Arc<StorageWriter>,
    storage: StateDir,
    requests: Receiver<SeenRequest>,
    heard: Vec<Heard>,
    /// The tab's number of the run each prompt was for, by its text.
    typed: HashMap<String, u64>,
    /// The tab's number of each run that started, by its session and the number it has there.
    runs: HashMap<(usize, u64), u64>,
    /// Where in `heard` the tab stopped following a run: an Esc on it, or a
    /// fresh loop under the tab.
    handovers: Vec<usize>,
    _state_dir: TempDir,
    _serial: MutexGuard<'static, ()>,
    _runtime: EnterGuard<'static>,
}

impl World {
    /// A new tab and its agent loop, as `SpawnCtx::spawn_runtime` builds
    /// them, with the bundled plugins and the test's own {plugin} loaded,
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
        let provider: Arc<dyn Provider> = Arc::new(ScriptedProvider {
            steps: Mutex::new(steps.into()),
            requests: seen_requests,
        });
        let model = test_model();
        let model_slot = Arc::new(ArcSwap::from_pointee(ModelSlot {
            model: model.clone(),
            provider,
        }));
        let permissions = Arc::new(PermissionManager::new(
            PermissionsConfig::default(),
            PathBuf::from(CWD),
            project::resolve_noninteractive(Path::new(CWD), TrustMode::Session).project_config,
            Arc::default(),
        ));
        let state_dir = TempDir::new().expect(STATE_DIR);
        let storage = StateDir::from_path(state_dir.path().to_path_buf());
        let writer = Arc::new(StorageWriter::new(storage.clone(), unbounded_channel().0));
        let open = OpenSession::fresh(&model.spec(), CWD, &storage);
        let session = open.session.clone();
        let deps = test_deps();
        deps.host.save_through(&writer);
        let handles = AgentHandles::spawn(
            &model_slot,
            open,
            AgentConfig::default(),
            ToolOutputLines::default(),
            &permissions,
            host.event_handle(),
            deps,
        );
        let mut tab = App::new(
            &model,
            session,
            storage.clone(),
            Arc::new(ArcSwapOption::empty()),
            Arc::default(),
            handles.mcp_reader(),
            handles.deps.mcp_config_errors.clone(),
            LuaCommandReader::empty(),
            KeymapReader::empty(),
            HintReader::empty(),
            InputRulesReader::empty(),
            Arc::clone(&writer),
            UiConfig::default(),
            INPUT_HISTORY_SIZE,
            permissions,
            Arc::from([]),
            host.event_handle(),
        );
        handles.apply_to_app(&mut tab);
        Self {
            handles,
            host,
            ui,
            tab,
            model_slot,
            writer,
            storage,
            requests,
            heard: Vec::new(),
            typed: HashMap::new(),
            runs: HashMap::new(),
            handovers: Vec::new(),
            _state_dir: state_dir,
            _serial: serial,
            _runtime: entered,
        }
    }

    pub(super) fn chat(&self) -> MakiId {
        self.tab.state.session.id
    }

    fn push(&mut self, run_id: u64, text: &str, displayed: bool) {
        self.typed.insert(text.to_owned(), run_id);
        self.handles.queue.push(QueuedInput {
            work: Work::Prompt(QueuedMessage {
                text: text.to_owned(),
                images: Vec::new(),
            }),
            run_id,
            displayed,
        });
    }

    /// An agent numbers its runs as its host does, and the scenarios go by the tab's own
    /// numbers. A run of no prompt comes behind all the tab knows.
    fn renumber(&mut self, session: usize, envelope: &mut Envelope) {
        // The tab's own host says this one, under the tab's number.
        if matches!(envelope.event, AgentEvent::QueueDrained) {
            return;
        }
        let said = (session, envelope.run_id);
        if envelope.subagent.is_none()
            && let AgentEvent::RunStarted { origin } = &mut envelope.event
        {
            let here = self.runs.iter().filter(|((of, _), _)| *of == session);
            let last = here.map(|(_, run)| *run).max().unwrap_or_default();
            let next = self.typed.values().fold(last, |last, run| last.max(*run)) + 1;
            let run = match origin {
                RunOrigin::Prompt { input, text } => {
                    let typed = self.typed.get(text.as_str()).map(|run| last.max(*run));
                    *input = typed.unwrap_or(next);
                    *input
                }
                _ => next,
            };
            self.runs.insert(said, run);
        }
        if let Some(run) = self.runs.get(&said) {
            envelope.run_id = *run;
        }
    }

    /// A prompt the tab sent as run {run_id} and drew right away. Like
    /// `App::start_run`, it moves the tab on to that run, never back.
    pub(super) fn prompt(&mut self, run_id: u64, text: &str) {
        self.tab.run_id = self.tab.run_id.max(run_id);
        self.push(run_id, text, true);
    }

    /// A message typed while the agent was busy, which the host has by the
    /// time this returns. The tab draws it only once the agent takes it.
    pub(super) fn queue_typed(&mut self, run_id: u64, text: &str) {
        self.push(run_id, text, false);
        until_host_read(&self.handles);
    }

    /// What the event loop says on the first pass over a tab. The host starts a run for
    /// each result from then on.
    pub(super) fn let_wakes(&self) {
        self.handles.queue.sync_hold(false);
    }

    /// Text typed into the tab's input box and left there unsent.
    pub(super) fn type_draft(&mut self, text: &str) {
        for typed in text.chars() {
            self.tab.update(Msg::Key(key(KeyCode::Char(typed))));
        }
    }

    /// Esc on {run_id}. It lands before this returns, like the event loop
    /// does it. On the run the tab follows, the tab moves past it like
    /// `handle_cancel`. On an older run it is an Esc that came late.
    pub(super) fn cancel(&mut self, run_id: u64) {
        self.handles.queue.cancel_through(run_id);
        if run_id >= self.tab.run_id {
            self.tab.run_id = run_id + 1;
            self.handovers.push(self.heard.len());
        }
    }

    /// What the event loop does when the user opens {session} in this tab:
    /// the tab leaves the session it had and adopts this one, and a fresh loop
    /// takes over from the one serving the old session.
    pub(super) fn open_session(&mut self, session: AppSession) {
        let model = self.model_slot.load().model.clone();
        let claimed = self
            .tab
            .apply_loaded_session(OpenSession::claimed(session, &self.storage), &model);
        self.handles.respawn(
            claimed,
            &self.model_slot,
            AgentConfig::default(),
            ToolOutputLines::default(),
            &mut self.tab,
            Respawn::Load,
        );
        self.handovers.push(self.heard.len());
    }

    /// Every event of the session on screen goes on to the tab, which draws it as its
    /// host would tell it, and looks at what that stored after each one, as it does every
    /// frame.
    #[track_caller]
    pub(super) fn wait_for(&mut self, is_wanted: impl Fn(&AgentEvent) -> bool) {
        let deadline = Instant::now() + WAIT;
        loop {
            let spoken = &mut self.handles.spoken;
            let (session, mut envelope) = wait_next(
                &mut spoken.rx,
                deadline.saturating_duration_since(Instant::now()),
            )
            .expect(NO_EVENT);
            let is_here = session == spoken.session;
            self.renumber(session, &mut envelope);
            let wanted = is_wanted(&envelope.event);
            self.heard.push(Heard {
                shown: is_here && envelope.subagent.is_none() && envelope.run_id == self.tab.run_id,
                fact: Fact::from(&envelope.event),
            });
            if is_here {
                self.tab.update(Msg::Agent(Box::new(envelope)));
                self.tab.checkpoint();
            }
            if wanted {
                return;
            }
        }
    }

    /// The loop reports it has no run left once the run's own cleanup is done.
    #[track_caller]
    pub(super) fn wait_idle(&mut self) {
        self.wait_for(|event| matches!(event, AgentEvent::QueueDrained));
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

    /// The loop is idle, without errors, and asked the model nothing the test
    /// did not take. The provider records a request before it answers and
    /// `QueueDrained` comes after the last answer, so `try_recv` is exact here.
    #[track_caller]
    pub(super) fn assert_settled(&self) {
        assert!(
            matches!(self.facts().last(), Some(Fact::QueueDrained)),
            "{NOT_IDLE}"
        );
        assert!(self.requests.try_recv().is_err(), "{EXTRA_REQUEST}");
        let errors: Vec<&str> = self
            .facts()
            .filter_map(|fact| match fact {
                Fact::Error(message) => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert!(errors.is_empty(), "{errors:?}");
    }

    /// Every event read so far, in the order the tab got them, shown or not.
    pub(super) fn facts(&self) -> impl Iterator<Item = &Fact> {
        self.heard.iter().map(|heard| &heard.fact)
    }

    fn shown(&self) -> impl Iterator<Item = &Fact> {
        self.heard
            .iter()
            .filter(|heard| heard.shown)
            .map(|heard| &heard.fact)
    }

    pub(super) fn origins(&self) -> Vec<RunOrigin> {
        self.facts()
            .filter_map(|fact| match fact {
                Fact::RunStarted(origin) => Some(origin.clone()),
                _ => None,
            })
            .collect()
    }

    /// The queued messages whose bubbles the tab was told to draw.
    pub(super) fn consumed(&self) -> Vec<&str> {
        self.facts()
            .filter_map(|fact| match fact {
                Fact::QueueItemConsumed(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// How every run the loop served ended.
    pub(super) fn done_reasons(&self) -> Vec<DoneReason> {
        reasons_of(self.facts())
    }

    /// How the runs the tab showed ended. The end of a run the tab stopped
    /// following never shows: Esc drew its own.
    pub(super) fn shown_done_reasons(&self) -> Vec<DoneReason> {
        reasons_of(self.shown())
    }

    /// Once the tab stops following a run, nothing that run sends later shows
    /// and nothing of the next run shows before it starts: the first event
    /// shown after a handover is a run starting.
    #[track_caller]
    fn assert_abandoned_runs_stay_hidden(&self) {
        for &at in &self.handovers {
            let first_shown = self.heard[at..].iter().find(|heard| heard.shown);
            assert!(
                first_shown.is_none_or(|heard| matches!(heard.fact, Fact::RunStarted(_))),
                "{ABANDONED_RUN_SHOWN}: {first_shown:?}"
            );
        }
    }

    /// Quits the way the event loop does: say what is left to say, end the loop, wait
    /// for the host and the writer, then read the session file back.
    #[track_caller]
    pub(super) fn quit(self) -> Quit {
        self.assert_abandoned_runs_stay_hidden();
        let shown_context_size = self
            .shown()
            .filter_map(|fact| match fact {
                Fact::Done { context_size, .. } => Some(*context_size),
                _ => None,
            })
            .last();
        let Self {
            handles,
            mut tab,
            writer,
            storage,
            requests,
            ..
        } = self;
        tab.leave();
        handles.cancel_all();
        let id = tab.state.session.id;
        drop(tab);
        let agent_loop = handles.into_task();
        runtime().block_on(async {
            timeout(WAIT, agent_loop)
                .await
                .expect(LOOP_KEPT_RUNNING)
                .expect(LOOP_FAILED);
        });
        let writer = Arc::into_inner(writer).expect(WRITER_SHARED);
        let unsaved = runtime().block_on(writer.shutdown(WAIT));
        assert!(unsaved.is_empty(), "{UNSAVED}: {unsaved:?}");
        Quit {
            saved: AppSession::load(id, &storage).expect(NOT_SAVED),
            untaken_requests: requests.try_iter().count(),
            shown_context_size,
        }
    }
}

/// What quitting leaves behind.
pub(super) struct Quit {
    /// The session file, read back the way a resume reads it.
    pub(super) saved: AppSession,
    /// Requests the model got that the scenario never took. The loop is gone,
    /// so the count is final.
    pub(super) untaken_requests: usize,
    shown_context_size: Option<u32>,
}

impl Quit {
    /// The file keeps exactly what the model read in {last}, then its
    /// {reply}, and the context size the tab showed last.
    #[track_caller]
    pub(super) fn assert_saved(&self, last: &SeenRequest, reply: &str) {
        let (answered, read) = self.saved.messages().split_last().expect(NOTHING_SAVED);
        assert_eq!(serialized(read), last.serialized(), "{TRANSCRIPT_DIFFERS}");
        assert_eq!(answered.role, Role::Assistant);
        assert_eq!(answered.first_text_content(), Some(reply));
        assert_eq!(
            Some(self.saved.meta.context_size),
            self.shown_context_size,
            "{GAUGE_DIFFERS}"
        );
    }
}
