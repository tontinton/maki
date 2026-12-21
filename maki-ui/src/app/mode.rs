use std::borrow::Cow;
use std::fs;
use std::mem;
use std::path::{Path, PathBuf};

use crate::agent::QueuedMessage;
use crate::components::DisplayMessage;
use crate::theme;
use maki_agent::{AgentInput, AgentMode, InputSource};
use maki_lua::agent_autocmd::HostEvent;
use maki_providers::RequestOptions;
use maki_storage::StateDir;
use maki_storage::plans;
use ratatui::style::{Color, Modifier, Style};
use tracing::debug;

use super::{App, Status};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Build,
    Plan,
}

impl Mode {
    pub(crate) fn style(&self) -> Style {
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
    /// The agent has nothing left to do, so the plan on disk is the one it
    /// hands over. Waiting for this instead of the first write means the user
    /// never approves a half-edited plan. After an error the user has that to
    /// deal with first.
    pub(crate) fn on_queue_drained(&mut self) {
        if self.state.mode == Mode::Plan && self.status == Status::Idle {
            self.offer_plan_revision();
        }
    }

    /// We read the file instead of watching tool results, because a plan can
    /// change in many ways: an edit, a write inside `batch` or
    /// `code_execution`, a subagent, an MCP tool. The file sees all of them.
    pub(super) fn offer_plan_revision(&mut self) -> bool {
        let Some(path) = self.state.plan.path() else {
            return false;
        };
        let content = match fs::read_to_string(path) {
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

    pub(super) fn enter_plan(&mut self) {
        self.state.plan.allocate_path(&self.storage);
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
                    debug_assert!(false, "Plan mode without path - invariant violated");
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
        let style = self.effective_mode_style().add_modifier(Modifier::BOLD);
        (label, style)
    }

    pub(crate) fn is_bash_input(&self) -> bool {
        self.input_box.buffer.value().starts_with('!')
    }

    pub(super) fn effective_mode_style(&self) -> Style {
        if self.is_bash_input() {
            theme::current().mode_bash
        } else {
            self.state.mode.style()
        }
    }

    /// The colour alone, for the parts that animate it.
    pub(super) fn effective_mode_color(&self) -> Color {
        self.effective_mode_style().fg.unwrap_or(Color::Reset)
    }

    /// A theme or a plugin that sets `[ui] separator` paints it, even when
    /// the paint resolves to nothing. Otherwise it dims while the agent in
    /// front works, so a running task's tab reads busy like a streaming
    /// main chat.
    pub(super) fn separator_style(&self) -> Style {
        let current = theme::current();
        if let Some(separator) = current.separator {
            return separator;
        }
        if self.active_chat_working() {
            current.input_border
        } else {
            Style::new().fg(self.effective_mode_color())
        }
    }
}

#[cfg(test)]
mod separator_tests {
    use super::*;
    use crate::app::tests::test_app;
    use crate::theme;
    use maki_agent::SpanStyle;
    use std::sync::MutexGuard;

    const SEP_PLUGIN: &str = "separator_tests";
    const SEP_SESSION: &str = "11111111-1111-1111-1111-111111111111";

    fn sep_session() -> maki_storage::id::MakiId {
        SEP_SESSION.parse().unwrap()
    }
    const SEP_NAMED_STYLE: &str = "error";

    /// The theme and its overrides are crate-global, so these tests take the
    /// same lock as the theme tests and start from no overrides at all.
    fn locked_clean_theme() -> (MutexGuard<'static, ()>, App) {
        let lock = theme::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        theme::clear_all_style_overrides_for_test();
        theme::set(
            theme::load_by_name(theme::BUNDLED_THEMES[0].name)
                .expect("the bundled default theme must parse"),
        );
        let app = test_app();
        (lock, app)
    }

    fn override_separator() {
        theme::set_style_override(
            sep_session(),
            SEP_PLUGIN,
            "separator",
            Some(SpanStyle::Named(SEP_NAMED_STYLE.into())),
        )
        .unwrap();
    }

    #[test]
    fn a_set_separator_wins_at_rest_and_while_working() {
        let (_lock, mut app) = locked_clean_theme();
        override_separator();

        let painted = theme::current().error;
        assert_eq!(app.separator_style(), painted, "wins over the mode colour");

        app.status = Status::Streaming;
        assert_eq!(app.separator_style(), painted, "wins over the busy dim");
    }

    #[test]
    fn an_unset_separator_follows_the_mode_and_the_busy_dim() {
        let (_lock, mut app) = locked_clean_theme();

        let mode = app.effective_mode_style();
        let separator = app.separator_style();
        assert_eq!(separator.fg, mode.fg, "the mode colour carries over");
        assert_eq!(
            separator.bg, None,
            "a badge-style mode background must not paint the whole border"
        );

        app.status = Status::Streaming;
        assert_eq!(app.separator_style(), theme::current().input_border);
    }

    /// The reviewer's case: a badge-style `[ui] mode_build` with a background
    /// paints the label, not the rule under the transcript.
    #[test]
    fn a_mode_background_stays_off_the_separator() {
        use maki_agent::types::InlineStyle;
        use maki_agent::{SpanColor, SpanStyle};

        const BADGE_BG: ratatui::style::Color = ratatui::style::Color::Rgb(9, 9, 9);

        let (_lock, app) = locked_clean_theme();
        theme::set_style_override(
            sep_session(),
            SEP_PLUGIN,
            "mode_build",
            Some(SpanStyle::Inline(InlineStyle {
                bg: Some(SpanColor::Rgb((9, 9, 9))),
                ..Default::default()
            })),
        )
        .unwrap();

        assert_eq!(
            app.effective_mode_style().bg,
            Some(BADGE_BG),
            "the mode label is a badge now"
        );
        assert_eq!(app.separator_style().bg, None);
        assert_eq!(
            app.separator_style().fg,
            Some(app.effective_mode_color()),
            "only the colour carries over"
        );
    }

    /// A paint that resolves to nothing still owns the name: the separator
    /// stops following the mode colour instead of quietly falling back.
    #[test]
    fn an_empty_paint_still_wins_over_the_fallbacks() {
        use maki_agent::types::{DefaultColor, InlineStyle};
        use maki_agent::SpanColor;

        let (_lock, mut app) = locked_clean_theme();
        theme::set_style_override(
            sep_session(),
            SEP_PLUGIN,
            "separator",
            Some(SpanStyle::Inline(InlineStyle {
                fg: Some(SpanColor::Default(DefaultColor::Default)),
                ..Default::default()
            })),
        )
        .unwrap();

        assert_eq!(app.separator_style(), Style::default());

        app.status = Status::Streaming;
        assert_eq!(app.separator_style(), Style::default());
    }
}
