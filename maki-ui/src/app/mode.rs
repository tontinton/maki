use std::borrow::Cow;
use std::fs;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};

use crate::agent::QueuedMessage;
use crate::components::DisplayMessage;
use crate::theme;
use maki_agent::{AgentInput, AgentMode, InputSource};
use maki_lua::agent_autocmd::HostEvent;
use maki_protocol::{ConfigChange, Mode as SessionMode, SessionConfig};
use maki_providers::{Model, RequestOptions, ThinkingConfig};
use maki_storage::StateDir;
use maki_storage::plans;
use maki_storage::sessions::StoredThinking;
use ratatui::style::{Color, Modifier, Style};
use tracing::{debug, warn};

use super::elsewhere::unknown_model;
use super::{App, Status};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Build,
    Plan,
}

impl Mode {
    pub(crate) fn color(&self) -> Color {
        match self {
            Self::Build => theme::current().mode_build,
            Self::Plan => theme::current().mode_plan,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum PlanState {
    #[default]
    None,
    Drafting(PathBuf),
    /// `revision` is the text the user was last shown. A plan restored from
    /// disk has none, because this transcript never showed it.
    Ready {
        path: PathBuf,
        revision: Option<String>,
    },
}

impl PlanState {
    pub(crate) fn path(&self) -> Option<&Path> {
        match self {
            Self::None => Option::None,
            Self::Drafting(path) | Self::Ready { path, .. } => Some(path),
        }
    }

    /// Remembers {content} as shown and says if it is new. Showing the same
    /// text again would only print the plan twice and wake plugins for nothing.
    pub(crate) fn offer(&mut self, content: &str) -> bool {
        let path = match self {
            Self::None => return false,
            Self::Ready {
                revision: Some(revision),
                ..
            } if revision == content => return false,
            Self::Drafting(path) | Self::Ready { path, .. } => mem::take(path),
        };
        *self = Self::Ready {
            path,
            revision: Some(content.to_owned()),
        };
        true
    }

    pub(crate) fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    pub(crate) fn allocate_path(&mut self, storage: &StateDir) {
        if matches!(self, Self::None) {
            *self = Self::Drafting(
                plans::new_plan_path(storage).unwrap_or_else(|_| PathBuf::from("plans/plan.md")),
            );
        }
    }
}

impl App {
    /// Whether the run that left nothing to run is one the tab follows.
    /// `run_id` is the tab's own id of it, `None` for a run it did not send. It
    /// is newer than the run the tab is at when that one read a prompt typed
    /// behind a rewind the host then refused.
    fn follows_drain(&self, run_id: Option<u64>) -> bool {
        run_id.map_or(!self.root_cut, |run_id| run_id >= self.first_live)
    }

    /// The run `run_id` left nothing to run, see [`Self::follows_drain`].
    pub(crate) fn drained(&mut self, run_id: Option<u64>) {
        match self.follows_drain(run_id) {
            true => self.on_queue_drained(),
            false => self.offer_due_plan(),
        }
    }

    /// The agent has nothing left to do, so the plan on disk is the one it
    /// hands over. Waiting for this instead of the first write means the user
    /// never approves a half-edited plan. After an error the user has that to
    /// deal with first, and the run of a result that waits may edit it again.
    pub(crate) fn on_queue_drained(&mut self) {
        if self.state.mode == Mode::Plan && self.status == Status::Idle {
            self.plan_due = self.plan_text();
        }
        self.offer_due_plan();
    }

    /// Offers the plan that is due once no run goes ahead of it. One that failed or was
    /// stopped on the way may have left another text half edited, and nobody is offered that.
    pub(super) fn offer_due_plan(&mut self) {
        let is_ahead =
            self.view.wakes || self.status == Status::Streaming || self.open_run().is_some();
        if self.state.mode != Mode::Plan || is_ahead {
            return;
        }
        let due = self.plan_due.take();
        if due.is_some() && due == self.plan_text() {
            self.offer_plan_revision();
        }
    }

    fn plan_text(&self) -> Option<String> {
        self.read_plan(self.state.plan.path()?).ok()
    }

    /// We read the file instead of watching tool results, because a plan can
    /// change in many ways: an edit, a write inside `batch` or
    /// `code_execution`, a subagent, an MCP tool. The file sees all of them.
    pub(super) fn offer_plan_revision(&mut self) -> bool {
        let Some(path) = self.state.plan.path() else {
            return false;
        };
        let content = match self.read_plan(path) {
            Ok(content) => content,
            Err(error) => {
                debug!(path = %path.display(), %error, "no plan revision to offer");
                return false;
            }
        };
        let path = path.display().to_string();
        if !self.state.plan.offer(&content) {
            return false;
        }
        self.main_chat()
            .push(DisplayMessage::plan(content, path.clone()));
        self.offer_plan_form(&path);
        self.fire_session_event(HostEvent::PlanReady { path: &path });
        true
    }

    /// The plan as its file has it. The one of another host is not on this disk, even if
    /// a file of that name is.
    pub(super) fn read_plan(&self, path: &Path) -> io::Result<String> {
        match self.elsewhere {
            Some(_) => Err(io::ErrorKind::Unsupported.into()),
            None => fs::read_to_string(path),
        }
    }

    pub(super) fn enter_plan(&mut self) {
        // Another host names the file itself, and tells it with its settings.
        if self.elsewhere.is_none() {
            self.state.plan.allocate_path(&self.storage);
        }
        self.state.mode = Mode::Plan;
    }

    /// The mode switch behind `maki.session.set_mode`, i.e. what Tab does
    /// without the toggling. Build mode is what makes the next prompt an
    /// implementation of the plan instead of another draft.
    pub(crate) fn set_mode(&mut self, mode: Mode) {
        match mode {
            Mode::Plan => self.enter_plan(),
            Mode::Build => self.state.mode = Mode::Build,
        }
        let mode = self.session_config().mode;
        self.tell_pick(ConfigChange::Mode { mode });
    }

    pub(super) fn toggle_mode(&mut self) -> Vec<super::Action> {
        match self.state.mode {
            Mode::Build => self.enter_plan(),
            Mode::Plan => self.state.mode = Mode::Build,
        };
        vec![]
    }

    pub(crate) fn agent_mode(&self) -> AgentMode {
        match self.state.mode {
            Mode::Plan => match self.state.plan.path() {
                Some(p) => AgentMode::Plan(p.to_path_buf()),
                None => {
                    debug_assert!(
                        self.elsewhere.is_some(),
                        "Plan mode without path - invariant violated"
                    );
                    AgentMode::Build
                }
            },
            Mode::Build => AgentMode::Build,
        }
    }

    /// Background subagents are capped by this same value, so they can never
    /// disagree with the chat's next prompt.
    pub(crate) fn request_options(&self) -> RequestOptions {
        RequestOptions {
            thinking: self.state.thinking,
            fast: self.state.fast,
            ..Default::default()
        }
    }

    /// The settings the host runs the tab's session with: what the next
    /// prompt would be sent under. What the user did not change on another host is as
    /// that has it.
    pub(crate) fn session_config(&self) -> SessionConfig {
        let shown = self.shown_config();
        match &self.elsewhere {
            Some(elsewhere) => elsewhere.as_told(shown),
            None => shown,
        }
    }

    pub(super) fn shown_config(&self) -> SessionConfig {
        let RequestOptions { thinking, fast, .. } = self.request_options();
        SessionConfig {
            model: self.state.model.spec(),
            mode: match self.state.mode {
                Mode::Build => SessionMode::Build,
                Mode::Plan => SessionMode::Plan {
                    path: self.state.plan.path().map(Path::to_path_buf),
                },
            },
            thinking: Some(StoredThinking::from(thinking).to_string()),
            fast,
            yolo: self.permissions.is_yolo(),
            workflow: self.state.workflow,
            context_window: self.state.context_window,
        }
    }

    /// Takes over the settings the host has, which another client changed
    /// or the host kept when it refused the tab's change. Returns what the host
    /// now knows of the tab's settings. A thinking level that followed the model,
    /// or that another client took back, is not among them, so it goes out as the
    /// tab's own change. Another host finds the level itself.
    pub(crate) fn adopt_config(&mut self, config: &SessionConfig) -> SessionConfig {
        let is_same_level = config.thinking == self.session_config().thinking;
        if config.model != self.state.model.spec() {
            match (Model::from_spec(&config.model), &self.elsewhere) {
                (Ok(model), _) => self.state.update_model(&model),
                (Err(_), Some(_)) => self.state.update_model(&unknown_model(&config.model)),
                (Err(error), None) => {
                    warn!(model = %config.model, %error, "a model this tab cannot show")
                }
            }
        }
        match &config.mode {
            SessionMode::Build => self.state.mode = Mode::Build,
            // The host's plan file, so every client plans into the same one.
            SessionMode::Plan { path: Some(path) } => {
                if self.state.plan.path() != Some(path.as_path()) {
                    self.state.plan = PlanState::Drafting(path.clone());
                }
                self.state.mode = Mode::Plan;
            }
            SessionMode::Plan { path: None } => self.enter_plan(),
        }
        if let Some(thinking) = config
            .thinking
            .as_deref()
            .filter(|_| !is_same_level)
            .and_then(|setting| StoredThinking::parse_setting(setting).ok())
        {
            self.state.pick_thinking(thinking.into());
        }
        if config.fast != self.state.fast {
            self.state.set_fast(config.fast);
        }
        if config.yolo != self.permissions.is_yolo() {
            self.permissions.set_session_yolo(Some(config.yolo));
        }
        self.state.workflow = config.workflow;
        if config.context_window != self.state.context_window {
            self.state.set_context_window(config.context_window);
            let model = self.state.catalog_model().clone();
            self.state.update_model(&model);
        }
        if self.elsewhere.is_some() {
            if config.thinking.is_none() && !is_same_level {
                self.state.pick_thinking(ThinkingConfig::Off);
            }
            self.takes_as_told(config.clone());
            return config.clone();
        }
        let mut known = self.session_config();
        if is_same_level || config.thinking.is_none() {
            known.thinking.clone_from(&config.thinking);
        }
        known
    }

    pub(crate) fn build_agent_input(&self, msg: &QueuedMessage) -> AgentInput {
        let RequestOptions { thinking, fast, .. } = self.request_options();
        AgentInput {
            message: msg.text.clone(),
            mode: self.agent_mode(),
            images: msg.images.clone(),
            preamble: Vec::new(),
            earlier: Vec::new(),
            thinking,
            fast,
            workflow: self.state.workflow,
            prompt: None,
            source: InputSource::Tui,
        }
    }

    pub(super) fn mode_label(&self) -> (Cow<'static, str>, Style) {
        let label: Cow<'static, str> = if self.is_bash_input() {
            "[BASH]".into()
        } else {
            match self.state.mode {
                Mode::Build => "[BUILD]".into(),
                Mode::Plan => "[PLAN]".into(),
            }
        };
        let style = Style::new()
            .fg(self.effective_mode_color())
            .add_modifier(Modifier::BOLD);
        (label, style)
    }

    pub(crate) fn is_bash_input(&self) -> bool {
        self.input_box.buffer.value().starts_with('!')
    }

    pub(super) fn effective_mode_color(&self) -> Color {
        if self.is_bash_input() {
            theme::current().mode_bash
        } else {
            self.state.mode.color()
        }
    }

    /// Dim while the agent in front works, so a running task's tab reads
    /// busy like a streaming main chat.
    pub(super) fn separator_style(&self) -> Style {
        if self.active_chat_working() {
            theme::current().input_border
        } else {
            Style::new().fg(self.effective_mode_color())
        }
    }
}
