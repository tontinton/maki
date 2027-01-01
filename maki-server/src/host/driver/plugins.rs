//! What plugins read of one session. What they change of it comes as the command a client
//! would send for it, see [`asked`].
//!
//! [`asked`]: crate::host::asked

use std::mem;
use std::path::PathBuf;
use std::sync::Arc;

use maki_agent::agent::{SessionExport, live_snapshot};
use maki_agent::chat_options;
use maki_agent::session::{SessionHeader, StoredSession};
use maki_agent::tools::MAIN_TASK_ID;
use maki_lua::session_snapshot::{
    MODE_BUILD, MODE_PLAN, STATUS_IDLE, STATUS_NEEDS_INPUT, STATUS_WORKING,
};
use maki_lua::{SessionQueueSnapshot, SessionSnapshot, UiReply};
use maki_protocol::{Ask, Mode, OpenWindow, PlanFile, PlanOffer, QueuedWork, SessionView, Task};
use maki_providers::ThinkingConfig;
use maki_providers::model::Model;
use maki_storage::id::MakiId;
use maki_storage::sessions::{StoredMode, StoredThinking};
use serde_json::{Value, json};

use super::Driver;
use super::settings::NO_CONFIG;
use crate::host::news::{Status, owner_name};
use crate::host::{MS_PER_SECOND, session_ref};

const MAIN_CHAT: &str = "Main";
const NOT_STORED: &str = "the session is on its way out";
const NO_THINKING: &str = "Thinking requires a model that supports it";
const UNKNOWN_TASK: &str = "unknown task: ";
const QUESTION: &str = "Question requested";
pub(in crate::host) const PLAN_READY: &str = "Plan ready";

fn attention(ask: &Ask) -> String {
    match ask {
        Ask::Permission(permission) => format!("Permission requested: {}", permission.tool),
        Ask::Question { .. } => QUESTION.into(),
        Ask::Auth { .. } => "Authentication required".into(),
    }
}

impl Driver {
    /// Fires what plugins have not heard of the session yet. One on its way out fired its
    /// last with `SessionEnd`.
    pub(super) fn tell_plugins(&mut self) {
        if self.runtime().is_none() {
            return;
        }
        let mut news = mem::take(&mut self.news);
        let have_tasks_moved = mem::take(&mut self.log.have_tasks_moved);
        if let Some(ui) = &self.ui {
            news.tell(self, have_tasks_moved, |event| ui.fire(event));
        }
        self.news = news;
    }

    pub(in crate::host) fn view(&self) -> &SessionView {
        &self.log.view
    }

    pub(in crate::host) fn folder(&self) -> PathBuf {
        self.cwd.clone()
    }

    pub(in crate::host) fn is_looked_at(&self) -> bool {
        match &self.ui {
            Some(ui) => ui.is_looked_at(),
            None => self.registration.looked_at() == self.chat(),
        }
    }

    /// Whether somebody shows what a plugin of `client` asks for, see [`Windows::whom`].
    ///
    /// [`Windows::whom`]: crate::host::ui::Windows::whom
    pub(in crate::host) fn can_ask(&self, client: Option<&str>) -> bool {
        let ui = self.ui.as_ref();
        ui.is_some_and(|ui| ui.whom(client, false).is_some())
    }

    /// Whether a prompt would start at once.
    pub(in crate::host) fn is_free(&self) -> bool {
        self.is_idle() && self.log.view.queue.is_empty()
    }

    pub(in crate::host) fn owner_of(&self, tool: &str) -> String {
        self.rows.owner_of(tool)
    }

    pub(in crate::host) fn status(&self) -> Status {
        let view = &self.log.view;
        let asked = view.asks.first().map(|asked| attention(&asked.ask));
        let is_working = self.is_at_work() || view.plan_offer == PlanOffer::Reading;
        let plan_waits = !is_working && self.awaits_plan_answer();
        let waits = |window: &OpenWindow| window.config.visible && window.config.needs_input;
        let attention = asked
            .or_else(|| view.ui.iter().any(waits).then(|| QUESTION.into()))
            .or_else(|| plan_waits.then(|| PLAN_READY.into()));
        let name = match &attention {
            Some(_) => STATUS_NEEDS_INPUT,
            None if is_working => STATUS_WORKING,
            None => STATUS_IDLE,
        };
        Status { name, attention }
    }

    /// Every stored session has one, before a client or the first prompt named it too.
    pub(in crate::host) fn shown_title(&self) -> String {
        let told = self.log.view.title.clone();
        let stored = || self.recorder.session().map(|stored| stored.title.clone());
        told.or_else(stored).unwrap_or_default()
    }

    /// As `maki.session` names it, whatever its clients call it.
    fn chat(&self) -> Option<MakiId> {
        session_ref(&self.session).ok().map(|session| session.id())
    }

    /// An entry of `maki.session.live()`.
    pub(in crate::host) fn listed(&self) -> Value {
        let Status { name, attention } = self.status();
        json!({
            "id": self.chat(),
            "title": self.shown_title(),
            "status": name,
            "attention": attention,
            "resumable": !self.log.view.root.transcript.is_empty(),
            "updated_at": self.log.updated_at() / MS_PER_SECOND,
            "focused": self.is_looked_at(),
        })
    }

    /// What `maki.session.read` answers of a live session. A model nobody can resolve, like
    /// one of a provider that is gone, keeps its name and the window the last turn told.
    pub(in crate::host) fn snapshot(&self) -> UiReply {
        let stored = self.recorder.session().ok_or(NOT_STORED)?;
        let view = &self.log.view;
        let config = view.config.as_ref().ok_or(NO_CONFIG)?;
        let model = self.model().ok();
        let asked = chat_options(&self.defaults());
        let settings = model.as_ref().map_or(asked, |model| asked.clamped(model));
        let context = view.context.as_ref();
        let window = model.map(|model| model.context_window);
        let is_prompt = |work: &QueuedWork| matches!(work, QueuedWork::Prompt { .. });
        let waiting = view.queue.iter().filter(|item| is_prompt(&item.work));
        let snapshot = SessionSnapshot {
            title: Some(self.shown_title()),
            model: config.model.clone(),
            mode: self.mode_name(),
            thinking: Some(settings.thinking.to_string()),
            fast: Some(settings.fast),
            status: self.status().name,
            focused: self.is_looked_at(),
            queue: Some(SessionQueueSnapshot {
                count: waiting.count(),
            }),
            context_size: context.and_then(|it| it.size).unwrap_or(0),
            context_window: window.or(context.map(|it| it.window)),
            cost: view.root.totals.cost,
            ..SessionSnapshot::stored(&stored)
        };
        serde_json::to_value(snapshot).map_err(|e| e.to_string())
    }

    /// A new session where this one is, on the same settings.
    pub(in crate::host) fn blank(&self) -> StoredSession {
        let cwd = self.cwd.to_string_lossy();
        let Some(config) = &self.log.view.config else {
            return StoredSession::new("", &cwd);
        };
        let mut session = StoredSession::new(&config.model, &cwd);
        let meta = &mut session.meta;
        meta.mode = Some(match config.mode {
            Mode::Build => StoredMode::Build,
            Mode::Plan { .. } => StoredMode::Plan,
        });
        meta.thinking = self.defaults().thinking;
        meta.thinking_explicit = config.thinking_picked;
        meta.fast = config.fast;
        meta.workflow = config.workflow;
        meta.context_window = config.context_window;
        // Its rules stay with this session.
        let permissions = self.runtime().map(|runtime| runtime.permissions());
        meta.yolo = permissions.and_then(|permissions| permissions.yolo_without_rules());
        session
    }

    fn mode_name(&self) -> &'static str {
        match self.mode() {
            Mode::Build => MODE_BUILD,
            Mode::Plan { .. } => MODE_PLAN,
        }
    }

    /// The mode, and the plan the session has in any of them.
    pub(in crate::host) fn plan(&self) -> (&'static str, Option<PlanFile>) {
        (self.mode_name(), self.log.view.plan_file.clone())
    }

    /// With what the agent has and nobody stored yet.
    pub(in crate::host) fn export(&self) -> Result<SessionExport, String> {
        let stored = self.recorder.session().ok_or(NOT_STORED)?;
        Ok(match live_snapshot(stored.id) {
            Some(live) => SessionExport::live(SessionHeader::of(&stored), &live),
            None => SessionExport::stored(Arc::unwrap_or_clone(stored)),
        })
    }

    /// The model of the settings under the session's cap. A switch shows here ahead of the
    /// connection it leads to.
    pub(in crate::host) fn model(&self) -> Result<Model, String> {
        let config = self.log.view.config.as_ref().ok_or(NO_CONFIG)?;
        let slot = self.connection.borrow().clone();
        let connected = slot.map(|slot| slot.model.clone());
        let model = match connected.filter(|model| model.spec() == config.model) {
            Some(model) => model,
            None => Model::from_spec(&config.model).map_err(|e| e.to_string())?,
        };
        Ok(model.capped_context(config.context_window).unwrap_or(model))
    }

    /// What `maki.model.get` answers.
    pub(in crate::host) fn model_state(&self) -> UiReply {
        let model = self.model()?;
        let settings = chat_options(&self.defaults()).clamped(&model);
        let config = self.log.view.config.as_ref();
        Ok(json!({
            "spec": model.spec(),
            "id": model.id,
            "provider": model.provider.to_string(),
            "thinking": settings.thinking.to_string(),
            "thinking_shown": settings.thinking.shown(&model).to_string(),
            "thinking_options": model.thinking_options(),
            "fast": settings.fast,
            "supports_thinking": model.supports_thinking(),
            "supports_fast": model.supports_fast(),
            "context_window": model.context_window,
            "context_window_override": config.and_then(|config| config.context_window),
        }))
    }

    /// The thinking `level` names on the model of now. An empty one turns it on or off.
    pub(in crate::host) fn thinking(&self, level: &str) -> Result<StoredThinking, String> {
        let model = self.model()?;
        if !model.supports_thinking() {
            return Err(NO_THINKING.into());
        }
        let now = chat_options(&self.defaults()).clamped(&model).thinking;
        // A model that always thinks has a floor for off, which has to read as off here, or
        // thinking never comes back on.
        let now = match now == ThinkingConfig::Off.clamped(&model) {
            true => ThinkingConfig::Off,
            false => now,
        };
        let picked = ThinkingConfig::parse(level.trim(), now)?.clamped(&model);
        Ok(StoredThinking::from(picked))
    }

    pub(in crate::host) fn task(&self, id: &str) -> Result<Task, String> {
        let mut tasks = self.log.view.tasks().into_iter();
        let task = tasks.find(|task| task.id() == id);
        task.ok_or_else(|| format!("{UNKNOWN_TASK}{id}"))
    }

    /// The chat itself first, which has no status.
    pub(in crate::host) fn tasks_for(&self, client: Option<&str>) -> Value {
        let shown = self.ui.as_ref().and_then(|ui| ui.task_shown_to(client));
        let session = self.chat();
        let tasks = self.log.view.tasks();
        let main = json!({
            "id": MAIN_TASK_ID,
            "session": session,
            "name": MAIN_CHAT,
            "focused": shown.is_none_or(|shown| shown == MAIN_TASK_ID),
        });
        let listed = tasks.iter().map(|task| {
            let id = task.id();
            let owner = task.owner.as_ref();
            let status: &str = task.status.into();
            json!({
                "focused": shown == Some(id.as_str()),
                "id": id,
                "session": session,
                "name": task.name,
                "status": status,
                "plugin": owner.map(|owner| owner_name(owner, |tool| self.owner_of(tool))),
                "tool": task.tool,
                "parent": task.parent,
                "part": task.part.is_some().then_some(true),
                "wrapper": task.is_wrapper(&tasks).then_some(true),
                "started_at": task.started_at.map(|at| at / MS_PER_SECOND),
                "ended_at": task.ended_at.map(|at| at / MS_PER_SECOND),
                "cost": task.cost,
            })
        });
        [main].into_iter().chain(listed).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::time::Duration;

    use futures::FutureExt;
    use maki_agent::tools::ToolRegistry;
    use maki_agent::tools::test_support::stub_ctx;
    use maki_agent::{AgentMode, ToolOutput};
    use maki_lua::session_snapshot::STATUS_STORED;
    use maki_lua::{Interaction, NO_UI_ERR, PluginHost};
    use maki_protocol::{
        AskKinds, BackgroundMode, ClientInfo, ClientKind, Command, CommandKey, ConfigChange,
        ExcludedTools, OpenSession, Policy, PromptInput, QuestionMode, RunCause, SessionApi,
        SessionEvent, SessionId, StartConfig, Subscriber,
    };
    use maki_storage::StateDir;
    use tempfile::TempDir;
    use test_case::test_case;
    use tokio::task::yield_now;
    use tokio::time::timeout;

    use super::*;
    use crate::host::asked::Asker;
    use crate::host::{HostParams, LocalHost, PluginUi, mint};
    use crate::lua::LuaHost;
    use crate::testing::{ScriptedProvider, ScriptedStack, Turn, Watch};

    const PLUGIN: &str = "reads";
    const READ: &str = "read_session";
    const HEARD: &str = "read_heard";
    /// Reads from a call, from the end of each turn and from the end of the session.
    const READS: &str = r#"
local heard = {}
for _, event in ipairs({ "TurnEnd", "SessionEnd" }) do
  maki.api.create_autocmd(event, { callback = function(ev)
    local read = assert(maki.session.read())
    assert(read.id == ev.data.session_id)
    read.event = event
    heard[#heard + 1] = read
  end })
end
maki.api.register_tool({
  name = "read_session",
  description = "reads a session, its own if none is named",
  schema = { type = "object", properties = { session = { type = "string" } } },
  audiences = { "main" },
  handler = function(input)
    local read, err = maki.session.read({ session = input.session })
    return (maki.json.encode(read or { error = err }))
  end,
})
maki.api.register_tool({
  name = "read_heard",
  description = "what the handlers read",
  schema = { type = "object", properties = {} },
  audiences = { "main" },
  handler = function() return (maki.json.encode({ heard = heard })) end,
})
"#;
    const NOTIFIES: &str = r#"
local is_done = false
maki.api.create_autocmd("TurnEnd", { callback = function(ev)
  if not is_done then
    is_done = true
    assert(maki.session.notify("look again", { session = ev.data.session_id, wake = true }))
  end
end })
"#;
    const CLIENT: &str = "read-tests";
    const PROMPT: &str = "go";
    const REPLY: &str = "done";
    const CALL: &str = "toolu_read";
    /// The model resolves it, unlike the one a session here opens on.
    const SWITCHED_TO: &str = "anthropic/claude-sonnet-4-6";
    const THINKING: &str = "high";
    const LONG_WAIT_MS: u64 = 3_600_000;
    const HANG_GUARD: Duration = Duration::from_secs(60);
    const HUNG: &str = "the test hung: what it waited for never came";
    /// More than a look takes to go to the driver and back.
    const ROUNDS: usize = 100;
    const TOO_FAST: &str = "a read went ahead of the event its handler heard of";
    const NO_OUTPUT: &str = "the call has an output";

    struct Rig {
        host: LocalHost,
        registry: Arc<ToolRegistry>,
        _plugins: PluginHost,
        cwd: TempDir,
        _state: TempDir,
    }

    impl Rig {
        fn new(turns: Vec<Turn>, has_ui: bool) -> Self {
            Self::with(READS, turns, has_ui)
        }

        fn with(source: &str, turns: Vec<Turn>, has_ui: bool) -> Self {
            let (cwd, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
            let registry = Arc::new(ToolRegistry::new());
            let interaction = match has_ui {
                true => Interaction::Clients,
                false => Interaction::None,
            };
            let mut plugins = PluginHost::start(Arc::clone(&registry), interaction, true).unwrap();
            plugins.load_source(PLUGIN, source).unwrap();
            let provider = ScriptedProvider::new(turns);
            let stack = ScriptedStack::with_registry(provider, Arc::clone(&registry));
            let storage = StateDir::from_path(state.path().to_path_buf());
            let host = LocalHost::new(HostParams {
                lua: Some(LuaHost::shared(plugins.event_handle())),
                ui: has_ui.then(|| PluginUi::of(&mut plugins, None)).flatten(),
                ..HostParams::new(Arc::new(stack), storage)
            });
            Self {
                host,
                registry,
                _plugins: plugins,
                cwd,
                _state: state,
            }
        }

        async fn open(&self, background: BackgroundMode) -> (SessionId, Watch) {
            let open = OpenSession::New {
                id: None,
                cwd: self.cwd.path().to_path_buf(),
                policy: Policy {
                    background,
                    questions: QuestionMode::Excluded,
                    tools: ExcludedTools::default(),
                },
                config: StartConfig::default(),
                mcp_servers: Vec::new(),
            };
            let session = self.host.open(open).await.unwrap().id;
            let subscriber = Subscriber {
                asks: AskKinds::default(),
                client: ClientInfo {
                    name: CLIENT.into(),
                    version: CLIENT.into(),
                    kind: ClientKind::Print,
                },
            };
            let watch = Watch::attach(&self.host, &session, subscriber).await;
            (session, watch)
        }

        async fn send(&self, watch: &Watch, command: Command) {
            let sent = self.host.send(&watch.id, CommandKey(mint()), command);
            sent.await.unwrap();
        }

        /// Has the plugin run `tool` for no session.
        async fn run(&self, tool: &str, input: Value) -> Value {
            let entry = self.registry.get(tool).unwrap();
            let call = entry.tool.parse(&input).unwrap();
            let ctx = stub_ctx(&AgentMode::Build);
            let ran = timeout(HANG_GUARD, call.execute(&ctx)).await.expect(HUNG);
            parsed(&ran.output.unwrap())
        }

        async fn read(&self, session: &SessionId) -> Value {
            self.run(READ, json!({ "session": session.0 })).await
        }

        /// What the handlers read, once `count` of them did.
        async fn heard(&self, count: usize) -> Vec<Value> {
            let heard = async {
                loop {
                    let told = self.run(HEARD, json!({})).await;
                    if let Some(heard) = told["heard"].as_array().filter(|it| it.len() >= count) {
                        return heard.clone();
                    }
                }
            };
            timeout(HANG_GUARD, heard).await.expect(HUNG)
        }
    }

    fn parsed(output: &ToolOutput) -> Value {
        serde_json::from_str(&output.as_text()).unwrap()
    }

    fn prompt() -> Command {
        let input = PromptInput {
            text: PROMPT.into(),
            images: Vec::new(),
        };
        Command::Prompt { input }
    }

    fn input_of(read: &Value) -> Option<u64> {
        read["usage"]["input_tokens"].as_u64()
    }

    async fn ended(watch: &mut Watch) {
        let end = watch.find(|told| {
            let is_end = matches!(told.event, SessionEvent::SessionEnded { .. });
            is_end.then_some(())
        });
        timeout(HANG_GUARD, end).await.expect(HUNG);
    }

    #[test_case(true ; "in_a_ui")]
    #[test_case(false ; "without_one")]
    #[tokio::test]
    async fn a_read_after_a_model_switch_names_the_new_model(has_ui: bool) {
        let rig = Rig::new(Vec::new(), has_ui);
        let (session, watch) = rig.open(BackgroundMode::Detached).await;
        let model = ConfigChange::Model {
            model: SWITCHED_TO.into(),
        };
        let thinking = ConfigChange::Thinking {
            thinking: Some(THINKING.into()),
        };
        for change in [model, thinking] {
            rig.send(&watch, Command::Config { change }).await;
        }

        let read = rig.read(&session).await;

        assert_eq!(read["model"], SWITCHED_TO, "{read}");
        assert_eq!(read["thinking"], THINKING, "{read}");
        assert_eq!(read["fast"], false, "{read}");
        assert_eq!(read["queue"]["count"], 0, "{read}");
        assert_eq!(read["status"], STATUS_IDLE, "{read}");
    }

    /// Each frontend with a policy of its own, and with the end it gives its session.
    #[test_case(BackgroundMode::Blocking, true ; "print")]
    #[test_case(BackgroundMode::KeepAlive { wait_ms: LONG_WAIT_MS }, true ; "sdk")]
    #[test_case(BackgroundMode::Detached, false ; "acp")]
    #[tokio::test]
    async fn a_handler_reads_the_totals_of_the_turn_that_ended(
        background: BackgroundMode,
        ends_input: bool,
    ) {
        let rig = Rig::new(vec![Turn::Text(REPLY), Turn::Text(REPLY)], false);
        let (session, mut watch) = rig.open(background).await;
        rig.send(&watch, prompt()).await;
        rig.heard(1).await;
        rig.send(&watch, prompt()).await;
        match ends_input {
            true => rig.send(&watch, Command::EndInput).await,
            false => {
                rig.heard(2).await;
                rig.host.close(session.clone()).await.unwrap();
            }
        }
        ended(&mut watch).await;

        let heard = rig.heard(3).await;
        let events: Vec<_> = heard.iter().map(|read| &read["event"]).collect();
        assert_eq!(events, ["TurnEnd", "TurnEnd", "SessionEnd"]);
        let spent = watch.view.root.totals.usage.input;
        let inputs: Vec<_> = heard.iter().map(input_of).collect();
        assert_eq!(inputs, [Some(spent / 2), Some(spent), Some(spent)]);
        for read in &heard {
            assert_eq!(read["status"], STATUS_IDLE, "{read}");
            assert_eq!(read["queue"]["count"], 0, "{read}");
        }
        let stored = rig.read(&session).await;
        assert_eq!(stored["status"], STATUS_STORED, "{stored}");
        assert_eq!(input_of(&stored), Some(spent));
    }

    #[tokio::test]
    async fn a_call_reads_its_own_session_at_work() {
        let script = vec![Turn::tool(CALL, READ, json!({})), Turn::Text(REPLY)];
        let rig = Rig::new(script, false);
        let (session, mut watch) = rig.open(BackgroundMode::Blocking).await;
        rig.send(&watch, prompt()).await;
        timeout(HANG_GUARD, watch.run_ended()).await.expect(HUNG);

        let mut calls = watch.view.root.calls.values();
        let output = calls.find_map(|state| state.call.output.as_deref());
        let read = parsed(output.expect(NO_OUTPUT));
        assert_eq!(read["id"], session.0.as_str(), "{read}");
        assert_eq!(read["status"], STATUS_WORKING, "{read}");
    }

    /// Under `maki -p`, whose input ended long before.
    #[tokio::test]
    async fn what_a_handler_starts_at_the_last_turn_still_runs() {
        let script = vec![Turn::Text(REPLY), Turn::Text(REPLY)];
        let rig = Rig::with(NOTIFIES, script, false);
        let keep_alive = BackgroundMode::KeepAlive {
            wait_ms: LONG_WAIT_MS,
        };
        let (_, mut watch) = rig.open(keep_alive).await;
        rig.send(&watch, prompt()).await;
        rig.send(&watch, Command::EndInput).await;
        ended(&mut watch).await;

        let causes: Vec<_> = watch.view.root.runs.iter().map(|run| &run.cause).collect();
        assert!(
            matches!(causes[..], [RunCause::Prompt { .. }, RunCause::Wake]),
            "{causes:?}"
        );
    }

    /// Code that runs for no session, as a timer does, means the one session of its process.
    /// ACP runs many, and none of them stands in.
    #[tokio::test]
    async fn a_read_for_no_session_is_about_the_only_one() {
        let rig = Rig::new(Vec::new(), false);
        let (session, _watch) = rig.open(BackgroundMode::Blocking).await;
        let read = rig.run(READ, json!({})).await;
        assert_eq!(read["error"], NO_UI_ERR, "{read}");

        rig.host.runs_only(&session);

        let read = rig.run(READ, json!({})).await;
        assert_eq!(read["id"], session.0.as_str(), "{read}");
        assert_eq!(read["focused"], true, "{read}");
    }

    /// Plugins hear of an event a moment ahead of the driver.
    #[tokio::test]
    async fn a_read_waits_for_the_event_that_is_on_its_way() {
        let rig = Rig::new(Vec::new(), false);
        let (session, _watch) = rig.open(BackgroundMode::Blocking).await;
        let id = session_ref(&session).unwrap().id();
        let asker = Asker {
            session: Some(id),
            client: None,
        };
        let hosted = rig.host.registry.find(id).unwrap();
        let passing = hosted.passing.lock().await;
        let mut look = pin!(rig.host.look(&asker, Driver::status));
        for _ in 0..ROUNDS {
            assert!(look.as_mut().now_or_never().is_none(), "{TOO_FAST}");
            yield_now().await;
        }
        drop(passing);
        assert!(timeout(HANG_GUARD, look).await.expect(HUNG).is_ok());
    }
}
