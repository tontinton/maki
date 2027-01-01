use std::borrow::Cow;
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::agent::apply_change;
use crate::theme;
use maki_protocol::{
    ConfigChange, Mode as SessionMode, PlanAct, PlanFile, PlanOffer, SessionConfig, SessionView,
};
use maki_providers::model::FastSupport;
use maki_providers::{FactSources, Model, ModelFamily, ModelPricing, ModelTier, ThinkingSupport};
use maki_storage::StateDir;
use maki_storage::plans;
use maki_storage::sessions::THINKING_OFF;
use ratatui::style::{Color, Modifier, Style};

use super::session_state::Asked;
use super::{Action, App};

const SPEC_SEPARATOR: char = '/';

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

    /// As the host has the file. A text that this transcript showed stays known.
    fn told(self, plan: Option<PlanFile>) -> Self {
        let Some(PlanFile { path, shown }) = plan else {
            return Self::None;
        };
        let revision = match self {
            Self::Ready {
                path: known,
                revision,
            } if known == path => revision,
            _ => Option::None,
        };
        match shown {
            true => Self::Ready { path, revision },
            false => Self::Drafting(path),
        }
    }

    /// The rows of the chat were drawn anew, without the plan.
    pub(super) fn forget_revision(&mut self) {
        if let Self::Ready { revision, .. } = self {
            *revision = None;
        }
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

/// A model no catalog of this machine has. Until the host says what it can do nothing is
/// ruled out, and a window of zero reads as unknown.
pub(super) fn unknown_model(spec: &str) -> Model {
    let (provider, id) = spec.split_once(SPEC_SEPARATOR).unwrap_or(("", spec));
    Model {
        id: id.to_owned(),
        provider: Arc::from(provider),
        tier: ModelTier::Medium,
        family: ModelFamily::Generic,
        supports_tool_examples_override: None,
        thinking_override: Some(ThinkingSupport::Yes),
        supports_vision_override: Some(true),
        supports_fast_override: Some(FastSupport::Supported),
        pricing: ModelPricing::ZERO,
        subsidised_by: None,
        discovered_free: false,
        max_output_tokens: None,
        turn_output_tokens: None,
        context_window: 0,
        thinking_fields: None,
        sources: FactSources::default(),
    }
}

/// The model `spec` as far as this build knows it.
fn model_of(spec: &str) -> Model {
    Model::from_spec(spec).unwrap_or_else(|_| unknown_model(spec))
}

/// `model` with what the host says of it over what this build knows.
pub(super) fn as_told(mut model: Model, view: &SessionView) -> Model {
    let spec = model.spec();
    let Some(told) = view.models.models.iter().find(|told| told.spec == spec) else {
        return model;
    };
    if let Some(window) = told.context_window {
        model.context_window = window;
    }
    if let Some(levels) = &told.levels {
        let thinks = !levels.is_empty();
        let always = thinks && levels.iter().all(|level| level != THINKING_OFF);
        model.thinking_override = ThinkingSupport::from_flags(Some(thinks), always);
    }
    if let Some(fast) = told.fast {
        model.supports_fast_override = Some(match fast {
            true => FastSupport::Supported,
            false => FastSupport::Unsupported,
        });
    }
    model.supports_vision_override = told.images.or(model.supports_vision_override);
    model
}

impl App {
    /// The user answers for the plan, or asks for it. The host does the rest, see [`PlanAct`].
    pub(super) fn act_on_plan(&mut self, act: PlanAct) -> Vec<Action> {
        let queue = self.attached_queue();
        #[cfg(test)]
        if queue.is_none() {
            return self.plan_alone(&act);
        }
        if let Some(queue) = queue {
            queue.act_on_plan(act);
        }
        Vec::new()
    }

    /// Nobody has to be asked about the plan any more.
    pub(super) fn dismiss_plan(&mut self) {
        self.act_on_plan(PlanAct::Dismiss);
    }

    pub(super) fn take_plan(&mut self) -> Vec<Action> {
        self.act_on_plan(PlanAct::Take)
    }

    /// The host reads what the last run left of the plan, so the session is not done yet.
    pub(super) fn is_plan_read(&self) -> bool {
        self.view.plan_offer == PlanOffer::Reading
    }

    /// The host told its plan file, which has the last word but for plan mode: there the path
    /// of the mode leads. What the tab takes over it need not tell the host.
    pub(super) fn follow_plan_file(&mut self) {
        // The offer went with the file it was for, and no word of its own says so.
        if self.view.plan_offer == PlanOffer::Closed {
            self.close_plan_form();
        }
        let told = self.view.plan_file.clone();
        let path = told.as_ref().map(|plan| plan.path.as_path());
        if self.state.mode == Mode::Plan && self.state.plan.path() != path {
            return;
        }
        let is_gone = told.is_none();
        self.state.plan = mem::take(&mut self.state.plan).told(told);
        if let Some(queue) = self.attached_queue() {
            queue.adopted_plan(self.kept().plan);
        }
        if is_gone {
            self.forget_plan_form();
        }
    }

    /// The host asks every client, and takes that back once one answered.
    pub(super) fn follow_plan_offer(&mut self) {
        match self.view.plan_offer.clone() {
            PlanOffer::Open { text } => self.show_plan(text),
            PlanOffer::Closed => self.close_plan_form(),
            PlanOffer::Reading => {}
        }
    }

    /// Whether the host still asks, for a client whose answer it did not take.
    pub(super) fn is_plan_offered(&self) -> bool {
        matches!(self.view.plan_offer, PlanOffer::Open { .. })
    }

    pub(super) fn enter_plan(&mut self) {
        // The host names the file, and tells it with its settings.
        #[cfg(test)]
        self.name_plan_alone();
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

    pub(super) fn toggle_mode(&mut self) -> Vec<Action> {
        self.set_mode(match self.state.mode {
            Mode::Build => Mode::Plan,
            Mode::Plan => Mode::Build,
        });
        vec![]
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
            thinking_picked: self.state.thinking_explicit,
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
        state.thinking_explicit = config.thinking_picked;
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
                    let told = self.view.plan_file.clone();
                    let told = told.filter(|plan| plan.path == *path);
                    let shown = told.is_some_and(|plan| plan.shown);
                    let path = path.clone();
                    self.state.plan = PlanState::None.told(Some(PlanFile { path, shown }));
                }
                self.state.mode = Mode::Plan;
            }
            SessionMode::Plan { path: None } => self.enter_plan(),
        }
        if config.yolo != self.permissions.is_yolo() {
            self.permissions.set_session_yolo(Some(config.yolo));
        }
    }

    /// The window the host measures against, which goes by its catalog and its settings. Those of
    /// a host in this process are known here, and a new cap shows ahead of the next turn, which
    /// is when a host tells of it.
    pub(super) fn take_told_window(&mut self) {
        if self.own_host.is_none()
            && let Some(context) = &self.view.context
        {
            self.state.take_window(context.window);
        }
    }

    /// Whether the tab has yet to show the level its host puts with the model the user
    /// picked last.
    #[cfg(test)]
    pub(crate) fn is_switching(&self) -> bool {
        self.attached_queue().is_some_and(|queue| {
            let shown = queue.shown_config();
            let is_behind = shown.is_some_and(|it| it.thinking != self.state.asked.thinking);
            queue.is_switching() || is_behind
        })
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
