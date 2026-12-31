use std::borrow::Cow;
use std::fs;
use std::io;
use std::mem;
use std::path::{Path, PathBuf};

use crate::agent::{QueuedMessage, apply_change};
use crate::components::DisplayMessage;
use crate::theme;
use maki_agent::{AgentInput, AgentMode, InputSource, SessionDefaults};
use maki_lua::agent_autocmd::HostEvent;
use maki_protocol::{ConfigChange, Mode as SessionMode, SessionConfig};
use maki_providers::{Model, ThinkingOption};
use maki_storage::StateDir;
use maki_storage::plans;
use ratatui::style::{Color, Modifier, Style};
use tracing::debug;

use super::elsewhere::{as_told, unknown_model};
use super::session_state::Asked;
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

/// The model `spec` as far as this build knows it.
fn model_of(spec: &str) -> Model {
    Model::from_spec(spec).unwrap_or_else(|_| unknown_model(spec))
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
        self.change(ConfigChange::Mode { mode });
    }

    pub(super) fn toggle_mode(&mut self) -> Vec<super::Action> {
        self.set_mode(match self.state.mode {
            Mode::Build => Mode::Plan,
            Mode::Plan => Mode::Build,
        });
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

    /// The settings the host runs the tab's session with, as the tab shows them.
    pub(crate) fn session_config(&self) -> SessionConfig {
        let Asked {
            model,
            thinking,
            fast,
        } = self.state.asked.clone();
        SessionConfig {
            model,
            mode: match self.state.mode {
                Mode::Build => SessionMode::Build,
                Mode::Plan => SessionMode::Plan {
                    path: self.state.plan.path().map(Path::to_path_buf),
                },
            },
            thinking,
            fast,
            yolo: self.permissions.is_yolo(),
            workflow: self.state.workflow,
            context_window: self.state.context_window,
        }
    }

    /// The user set what `change` says. The host hears of it right away, ahead of a prompt
    /// that is meant to run under it, and the tab shows it until the host says otherwise.
    /// A tab that has no host yet starts its session on it.
    pub(crate) fn change(&mut self, change: ConfigChange) {
        let mut config = self.session_config();
        apply_change(&mut config, &change);
        if let Some(queue) = self.attached_queue() {
            queue.change(change);
        }
        self.show_config(&config);
    }

    /// Shows `config`, which are the settings of the host under what the tab changed since.
    pub(crate) fn show_config(&mut self, config: &SessionConfig) {
        let state = &mut self.state;
        let is_switch = config.model != state.asked.model;
        // Another client can have picked one too.
        state.thinking_explicit |= self.saved.is_thinking_picked();
        if is_switch || config.context_window != state.context_window {
            state.context_window = config.context_window;
            let model = match is_switch {
                true => model_of(&config.model),
                false => state.catalog_model().clone(),
            };
            state.update_model(&as_told(model, &self.view));
        }
        state.ask(Asked {
            model: config.model.clone(),
            thinking: config.thinking.clone(),
            fast: config.fast,
        });
        state.workflow = config.workflow;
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
        if config.yolo != self.permissions.is_yolo() {
            self.permissions.set_session_yolo(Some(config.yolo));
        }
    }

    /// Whether the tab has yet to show the level its host puts with the model the user
    /// picked last. Plugins hear of a model and its level together.
    pub(crate) fn is_switching(&self) -> bool {
        self.attached_queue().is_some_and(|queue| {
            let shown = queue.shown_config();
            let is_behind = shown.is_some_and(|it| it.thinking != self.state.asked.thinking);
            queue.is_switching() || is_behind
        })
    }

    /// The levels the model takes here, of those the host offers.
    pub(super) fn thinking_options(&self) -> Vec<ThinkingOption> {
        let mut options = self.state.model.thinking_options();
        let mut models = self.view.models.iter();
        let told = models.find(|told| told.spec == self.state.asked.model);
        if let Some(levels) = told.and_then(|told| told.levels.as_ref()) {
            options.retain(|option| levels.iter().any(|level| level == option.name));
        }
        options
    }

    /// The host fills in the level and fast mode, which are its own to settle.
    pub(crate) fn build_agent_input(&self, msg: &QueuedMessage) -> AgentInput {
        let defaults = SessionDefaults {
            workflow: self.state.workflow,
            ..SessionDefaults::default()
        };
        AgentInput::from_defaults(
            msg.text.clone(),
            self.agent_mode(),
            msg.images.clone(),
            defaults,
            InputSource::Tui,
        )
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
