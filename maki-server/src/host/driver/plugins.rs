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
        self.ui.as_ref().is_some_and(|ui| ui.is_looked_at())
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
        let is_working = self.is_busy() || view.plan_offer == PlanOffer::Reading;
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

    pub(in crate::host) fn snapshot(&self) -> UiReply {
        let stored = self.recorder.session().ok_or(NOT_STORED)?;
        let view = &self.log.view;
        let model = self.model()?;
        let settings = chat_options(&self.defaults).clamped(&model);
        let is_prompt = |work: &QueuedWork| matches!(work, QueuedWork::Prompt { .. });
        let waiting = view.queue.iter().filter(|item| is_prompt(&item.work));
        let snapshot = SessionSnapshot {
            title: Some(self.shown_title()),
            model: model.spec(),
            mode: self.mode_name(),
            thinking: Some(settings.thinking.to_string()),
            fast: Some(settings.fast),
            status: self.status().name,
            focused: self.is_looked_at(),
            queue: Some(SessionQueueSnapshot {
                count: waiting.count(),
            }),
            context_size: view.context.as_ref().and_then(|it| it.size).unwrap_or(0),
            context_window: Some(model.context_window),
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
        let thinking = config.thinking.as_deref();
        let meta = &mut session.meta;
        meta.mode = Some(match config.mode {
            Mode::Build => StoredMode::Build,
            Mode::Plan { .. } => StoredMode::Plan,
        });
        meta.thinking = thinking.and_then(|level| StoredThinking::parse_setting(level).ok());
        meta.thinking_explicit = self.is_thinking_picked;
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
        let config = self.log.view.config.as_ref().ok_or(super::NO_CONFIG)?;
        let slot = self
            .runtime()
            .and_then(|it| it.connection().borrow().clone());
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
        let settings = chat_options(&self.defaults).clamped(&model);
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
        let now = chat_options(&self.defaults).clamped(&model).thinking;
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
